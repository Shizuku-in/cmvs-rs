//! Scene draw-queue preparation and software rendering.
//!
//! Use [`render_scene`] to produce an RGBA frame, or [`prepare_scene`] to obtain a
//! [`RenderFrame`] for a GPU backend. Both paths share object ordering and layer
//! preparation. Pass host-generated glyph and window objects as additional objects.
//!
//! Invalid dimensions and unsupported transforms or effect combinations return
//! [`FormatError`] during queue preparation.
use crate::{
    FormatError, MAX_PAYLOAD,
    render::camera::CameraHost,
    render::raster::RgbaImage,
    render::scene::{DrawState, MaskTransition, ObjectImage, SceneHost, SceneObject},
};

pub mod cvns;
pub mod shader;

#[derive(Clone, Copy)]
pub enum Layer<'a> {
    /// World-space inverse-view billboard: full texture, wrapped linear sampling,
    /// alpha blending and no depth writes (original queue 5).
    Billboard {
        image: &'a ObjectImage,
        quad: [f32; 4],
        alpha: u32,
    },
    Image {
        image: &'a ObjectImage,
        /// Source x/y/width/height.
        rect: [i64; 4],
        /// Top-left destination corner: position minus origin.
        corner: [i64; 2],
        alpha: u32,
        /// The mask transition shading this slot object (not its children).
        mask: Option<&'a MaskTransition>,
        screen_mask: Option<&'a ObjectImage>,
        blend: Blend,
    },
    /// A projected or scaled 2D image, sampled over a device-space quad.
    Projected {
        image: &'a ObjectImage,
        /// Source x/y/width/height.
        rect: [i64; 4],
        /// Left/top/right/bottom in device coordinates, whose pixel centers are integers.
        quad: [f32; 4],
        alpha: u32,
        blend: Blend,
    },
    /// A projected or logically scaled image with a texture-space transition mask.
    ProjectedMasked {
        image: &'a ObjectImage,
        rect: [i64; 4],
        quad: [f32; 4],
        alpha: u32,
        mask: &'a MaskTransition,
        blend: Blend,
    },
    /// A rotated 2D image: device-space corners in strip order top-left, top-right,
    /// bottom-left, bottom-right of the source rectangle.
    Rotated {
        image: &'a ObjectImage,
        /// Source x/y/width/height in texels; tessellated world cells may span fractions.
        rect: [f32; 4],
        corners: [[f32; 2]; 4],
        alpha: u32,
        mask: Option<&'a MaskTransition>,
        blend: Blend,
    },
    Solid {
        rect: [i64; 4],
        color: [u8; 3],
        alpha: u32,
        screen_mask: Option<&'a ObjectImage>,
        blend: Blend,
    },
    Cvns(cvns::Draw<'a>),
    Fade(&'a crate::render::fade::Fade),
}

/// Blend mode applied when compositing a draw command onto the render target.
// Device blend state chosen by 0x140020340 through 0x14001bc20.
#[derive(Clone, Copy)]
pub enum Blend {
    /// Device mode 0: blending disabled, the texel color replaces the target.
    Replace,
    /// Device mode 1: SRCALPHA / INVSRCALPHA.
    Alpha,
    /// Device mode 2: SRCALPHA / ONE, saturated by the 8-bit target.
    Additive,
    BlackReplace,
    BlackAlpha,
    BlackAdditive,
}

impl Blend {
    fn subtract_white(self) -> Self {
        match self {
            Self::Replace | Self::BlackReplace => Self::BlackReplace,
            Self::Alpha | Self::BlackAlpha => Self::BlackAlpha,
            Self::Additive | Self::BlackAdditive => Self::BlackAdditive,
        }
    }
    fn alpha(self) -> Self {
        match self {
            Self::BlackReplace | Self::BlackAlpha | Self::BlackAdditive => Self::BlackAlpha,
            _ => Self::Alpha,
        }
    }
}

/// The verified textured paths supply white diffuse RGB (0x1400238a0). Stage 0
/// COLORARG1=TEXTURE, COLORARG2=DIFFUSE, so SUBTRACT saturates RGB to black while
/// leaving the independent alpha operation intact. Solid primitives have no primary texture.
fn texture_operation(mut layer: Layer<'_>, enabled: bool) -> Layer<'_> {
    if enabled {
        match &mut layer {
            // A transition's pixel shader (0x140028af0) replaces fixed-function
            // texture stages, so COLOROP has no effect while that shader is bound.
            Layer::Image {
                blend, mask: None, ..
            }
            | Layer::Projected { blend, .. }
            | Layer::Rotated {
                blend, mask: None, ..
            } => *blend = blend.subtract_white(),
            _ => {}
        }
    }
    layer
}

/// Draw word 1 (0x204b): 1 alpha, 2 additive. 0x140020340 falls back to device mode 0 when
/// the image has no alpha channel (image +1152) and the effective opacity is at least 255.
/// Modes 0 and 3 (INVDESTCOLOR / ONE) are unused by this title and rejected by `check`.
/// A masked object keeps the verified alpha path; other modes with a mask are not verified.
fn blend(
    words: &[u32; 22],
    image: &ObjectImage,
    alpha: i64,
    masked: bool,
) -> Result<Blend, FormatError> {
    if masked {
        if words[1] != 1 {
            return Err(FormatError(
                "mask transition on an additive object is not verified",
            ));
        }
        return Ok(Blend::Alpha);
    }
    Ok(if !image.alpha && alpha >= 255 {
        Blend::Replace
    } else if words[1] == 2 {
        Blend::Additive
    } else {
        Blend::Alpha
    })
}

/// A main queue entry and the children 0x14003de80 attaches to its sublist (flag bit 1).
struct Entry<'a> {
    order: f32,
    layer: Option<Layer<'a>>,
    children: Vec<(f32, Layer<'a>)>,
}

/// Only blend modes 1/2, crop, origin, position, order and opacity may differ from the
/// constructor values; a projected object (coordinate mode 2/3) also keeps its world XYZ
/// (words 11..14) and projection inputs (15/16). Both paths accept finite nonnegative
/// XY scale and a rotation (word 20); fade factors
/// in 0..256 are used by image replacement. A 2D object's color word also selects
/// the solid rectangle color and whether its children inherit the parent's image.
fn check(words: &[u32; 22], projected: bool) -> Result<(), FormatError> {
    let mut allowed = DrawState::default().words;
    if matches!(words[1], 1 | 2) {
        allowed[1] = words[1];
    }
    allowed[2..11].copy_from_slice(&words[2..11]);
    if projected {
        allowed[0] = words[0];
        allowed[11..14].copy_from_slice(&words[11..14]);
        allowed[15..17].copy_from_slice(&words[15..17]);
    }
    for i in 18..20 {
        let scale = f32::from_bits(words[i]);
        if scale.is_finite() && scale >= 0.0 {
            allowed[i] = words[i];
        }
    }
    if !projected {
        allowed[14] = words[14];
    }
    allowed[17] = words[17];
    allowed[20] = words[20];
    if words[21] <= 256 {
        allowed[21] = words[21];
    }
    if *words != allowed {
        return Err(FormatError("unsupported scene transform or blend mode"));
    }
    Ok(())
}

/// Harouse x86 0x411120's jump table sends both modes 0 and 1 to 0x411142.
/// Keep the stored mode for child matching; normalize only the validation copy.
fn check_screen(words: &[u32; 22], allow_mode_one: bool) -> Result<(), FormatError> {
    let mut checked = *words;
    if allow_mode_one && checked[0] == 1 {
        checked[0] = 0;
    }
    check(&checked, false)
}

/// Order key as inserted by 0x14003ddd0: the layer word as i32, converted to f32.
fn order(words: &[u32; 22]) -> f32 {
    words[10] as i32 as f32
}

/// The transition samples the second texture at the source image's texel coordinates.
fn check_mask_rect(
    image: &ObjectImage,
    rect: [i64; 4],
    mask: &MaskTransition,
) -> Result<(), FormatError> {
    let [w, h] = [image.pixels.width(), image.pixels.height()];
    if rect != [0, 0, i64::from(w), i64::from(h)]
        || [mask.mask.pixels.width(), mask.mask.pixels.height()] != [w, h]
    {
        return Err(FormatError(
            "mask transition on a cropped or differently sized image is not verified",
        ));
    }
    Ok(())
}

/// Builds an image layer, or None when the object draws nothing (empty rect, zero alpha).
fn image_layer<'a>(
    image: &'a ObjectImage,
    words: &[u32; 22],
    position: [i64; 2],
    alpha: i64,
    mask: Option<&'a MaskTransition>,
    inherited: Option<([f32; 2], [f32; 2])>,
    screen_scale: f32,
) -> Result<Option<Layer<'a>>, FormatError> {
    let [sx, sy, w, h] = [2, 3, 4, 5].map(|i| i64::from(words[i] as i16));
    if w <= 0 || h <= 0 || alpha <= 0 {
        return Ok(None);
    }
    if let Some(mask) = mask {
        check_mask_rect(image, [sx, sy, w, h], mask)?;
    }
    let scale = [words[18], words[19]].map(f32::from_bits);
    // 0x140022500 divides the signed hundredths by 100.0f; only a zero angle skips rotation.
    let degrees = words[20] as i32 as f32 / 100.0;
    if degrees != 0.0 {
        if mask.is_some() {
            return Err(FormatError("rotated 2D mask rendering is not verified"));
        }
        let (position, scale) = inherited.unwrap_or((position.map(|v| v as f32), scale));
        if scale.contains(&0.0) {
            return Ok(None);
        }
        let origin = [words[6] as i16, words[7] as i16].map(i64::from);
        let corners = rotated_corners(position, scale, origin, [w, h], degrees, screen_scale);
        if !corners.as_flattened().iter().all(|v| v.is_finite()) {
            return Err(FormatError("rotated 2D image extent is not finite"));
        }
        return Ok(Some(Layer::Rotated {
            image,
            rect: [sx, sy, w, h].map(|v| v as f32),
            corners,
            alpha: alpha.min(255) as u32,
            mask: None,
            blend: blend(words, image, alpha, false)?,
        }));
    }
    if inherited.is_some() || scale != [1.0; 2] || screen_scale != 1.0 {
        if mask.is_some() && screen_scale == 1.0 {
            return Err(FormatError("scaled 2D mask rendering is not verified"));
        }
        let (position, scale) = inherited.unwrap_or((position.map(|v| v as f32), scale));
        if scale.contains(&0.0) {
            return Ok(None);
        }
        let origin = [words[6] as i16, words[7] as i16].map(f32::from);
        let quad = [
            position[0] - origin[0] * scale[0],
            position[1] - origin[1] * scale[1],
            position[0] + (w as f32 - origin[0]) * scale[0],
            position[1] + (h as f32 - origin[1]) * scale[1],
        ]
        .map(|v| v * screen_scale - 0.5);
        if !quad.iter().all(|v| v.is_finite()) {
            return Err(FormatError("scaled 2D image extent is not finite"));
        }
        if let Some(mask) = mask {
            return Ok(Some(Layer::ProjectedMasked {
                image,
                rect: [sx, sy, w, h],
                quad,
                alpha: alpha.min(255) as u32,
                mask,
                blend: blend(words, image, alpha, true)?,
            }));
        }
        return Ok(Some(Layer::Projected {
            image,
            rect: [sx, sy, w, h],
            quad,
            alpha: alpha.min(255) as u32,
            blend: blend(words, image, alpha, false)?,
        }));
    }
    Ok(Some(Layer::Image {
        image,
        rect: [sx, sy, w, h],
        corner: [
            position[0] - i64::from(words[6] as i16),
            position[1] - i64::from(words[7] as i16),
        ],
        alpha: alpha.min(255) as u32,
        mask,
        screen_mask: None,
        blend: blend(words, image, alpha, mask.is_some())?,
    }))
}

/// `cvttss2si`: out-of-range and NaN inputs give the integer indefinite value.
fn truncate(v: f32) -> i32 {
    if v.is_nan() || !(-2_147_483_648.0..2_147_483_648.0).contains(&v) {
        i32::MIN
    } else {
        v as i32
    }
}

/// The single-texture rotated branch of 0x140022500 (`0x14002263b..0x140022a52`): the
/// rotated local corners move by the position and the device's half-pixel offset (device
/// factor 1). Rotation is about the object's own position.
fn rotated_corners(
    position: [f32; 2],
    scale: [f32; 2],
    origin: [i64; 2],
    size: [i64; 2],
    degrees: f32,
    screen_scale: f32,
) -> [[f32; 2]; 4] {
    rotated_local(scale, origin, size, degrees).map(|[x, y]| {
        [
            (x + position[0]) * screen_scale - 0.5,
            (y + position[1]) * screen_scale - 0.5,
        ]
    })
}

/// Local corners top-left, top-right, bottom-left, bottom-right: the scaled offsets from
/// the origin, in single precision. With θ = (360 − degrees) · 0.017453292 they become
/// x' = s·y + c·x and y' = c·y − x·s, each truncated toward zero to hundredths. Shared by
/// 0x140022500 (2D) and 0x140024020 (`0x1400240b2..0x140024223`, projected local layout).
/// The binary's static CRT cosf/sinf are approximated by rounding f64 results.
fn rotated_local(
    scale: [f32; 2],
    origin: [i64; 2],
    [w, h]: [i64; 2],
    degrees: f32,
) -> [[f32; 2]; 4] {
    let [left, right] = [-origin[0], w - origin[0]].map(|v| v as f32 * scale[0]);
    let [top, bottom] = [-origin[1], h - origin[1]].map(|v| v as f32 * scale[1]);
    let theta = (360.0 - degrees) * 0.017_453_292;
    let (sin, cos) = (f64::from(theta).sin() as f32, f64::from(theta).cos() as f32);
    let hundredths = |v: f32| truncate(v * 100.0) as f32 / 100.0;
    [[left, top], [right, top], [left, bottom], [right, bottom]]
        .map(|[x, y]| [hundredths(sin * y + cos * x), hundredths(cos * y - x * sin)])
}

/// HAROUSE 0x413a10 -> 0x4126c0: rotate projected, scaled child corners
/// around the parent's origin, before adding the projected position. x87 keeps
/// products in extended precision until integer truncation; f64 approximates it.
fn projected_parent_rotation([x, y]: [f32; 2], degrees: f32) -> [f32; 2] {
    let theta = ((360.0 - f64::from(degrees)) * f64::from(0.017_453_292f32)) as f32;
    let (sin, cos) = (f64::from(theta).sin() as f32, f64::from(theta).cos() as f32);
    let (sin, cos, x, y) = (f64::from(sin), f64::from(cos), f64::from(x), f64::from(y));
    [sin * y + cos * x, cos * y - x * sin].map(|v| {
        let value = v * 100.0;
        let integer = if !(-2_147_483_648.0..2_147_483_648.0).contains(&value) {
            i32::MIN
        } else {
            value as i32
        };
        (f64::from(integer) / 100.0) as f32
    })
}

/// KUNADO 0x140061130 -> 0x140036200: roll is truncated to signed hundredths,
/// reduced modulo 36000, and applied only when positive. Round screen coordinates
/// before rotating about half the camera's screen size, then truncate to hundredths.
fn camera_roll_point(point: [f32; 2], center: [f32; 2], roll: i32) -> [f32; 2] {
    let [x, y] = [0, 1].map(|i| (point[i] + 0.5).floor() - center[i]);
    let theta = (360.0 - roll as f32 / 100.0) * 0.017_453_292;
    let (sin, cos) = (f64::from(theta).sin() as f32, f64::from(theta).cos() as f32);
    let rotated =
        [sin * y + cos * x, cos * y - x * sin].map(|v| truncate(v * 100.0) as f32 / 100.0);
    [0, 1].map(|i| rotated[i] + center[i])
}

/// Untextured 2D branch of 0x140020340 / 0x1400233e0. The color's alpha byte
/// selects child image inheritance, but vertex alpha comes from opacity and fade.
fn solid_layer<'a>(
    words: &[u32; 22],
    position: [i64; 2],
    alpha: i64,
    screen_scale: f32,
) -> Result<Option<Layer<'a>>, FormatError> {
    let [w, h] = [4, 5].map(|i| i64::from(words[i] as i16));
    if w <= 0 || h <= 0 || alpha <= 0 {
        return Ok(None);
    }
    if words[18..20] != [1.0f32.to_bits(); 2] {
        return Err(FormatError(
            "scaled solid rectangle rendering is not verified",
        ));
    }
    if words[20] != 0 {
        return Err(FormatError(
            "rotated solid rectangle rendering is not verified",
        ));
    }
    let [b, g, r, _] = words[14].to_le_bytes();
    Ok(Some(Layer::Solid {
        // Solid layers store covered pixel bounds. Match the native float vertex
        // multiply followed by -0.5 before taking the integer pixel-center span.
        rect: {
            let [x, y] = [0, 1].map(|i| position[i] - i64::from(words[6 + i] as i16));
            if screen_scale == 1.0 {
                [x, y, w, h]
            } else {
                let [l, t, r, b] =
                    [x, y, x + w, y + h].map(|v| (v as f32 * screen_scale - 0.5).ceil() as i64);
                [l, t, r - l, b - t]
            }
        },
        color: [r, g, b],
        alpha: alpha.min(255) as u32,
        screen_mask: None,
        blend: if alpha >= 255 {
            Blend::Replace
        } else if words[1] == 2 {
            Blend::Additive
        } else {
            Blend::Alpha
        },
    }))
}

/// 0x14003b420/0x140020340 for a child of a top-level object. Without its own image the
/// child uses the parent's only when its +56 color has a zero alpha byte.
/// Flag bit 0 inherits the parent's position, scale and opacity.
fn child_layer<'a>(
    parent: &'a SceneObject,
    parent_words: &[u32; 22],
    child: &'a SceneObject,
    words: &[u32; 22],
    screen_scale: f32,
) -> Result<Option<Layer<'a>>, FormatError> {
    let image = child.image.as_ref().or_else(|| {
        parent
            .image
            .as_ref()
            .filter(|_| words[14] & 0xff00_0000 == 0)
    });
    let own = [words[8] as i32, words[9] as i32].map(i64::from);
    let (position, alpha) = if child.flags & 1 != 0 {
        let (opacity, parent_opacity) = (words[17] as i32, parent_words[17] as i32);
        if opacity < 0 || parent_opacity < 0 {
            return Err(FormatError(
                "negative opacity with parent inheritance is not verified",
            ));
        }
        let base = [parent_words[8] as i32, parent_words[9] as i32].map(i64::from);
        // Fade factors are the constructor's 256, so (256 * 256 * (c * p / 255)) >> 16.
        (
            [base[0] + own[0], base[1] + own[1]],
            i64::from(
                (words[21]
                    .wrapping_mul(parent_words[21])
                    .wrapping_mul((opacity * parent_opacity / 255) as u32) as i32)
                    >> 16,
            ),
        )
    } else {
        (
            own,
            i64::from((words[17].wrapping_mul(words[21]) as i32) >> 8),
        )
    };
    // 0x140020d75..0x140020dcc: parent X scale applies to both child position
    // components; local corners use the product of the corresponding XY scales.
    let inherited = if child.flags & 1 != 0 && parent_words[18..20] != [1.0f32.to_bits(); 2] {
        let parent_scale = [parent_words[18], parent_words[19]].map(f32::from_bits);
        Some((
            [0, 1].map(|i| own[i] as f32 * parent_scale[0] + parent_words[8 + i] as i32 as f32),
            [0, 1].map(|i| f32::from_bits(words[18 + i]) * parent_scale[i]),
        ))
    } else {
        None
    };
    match image {
        Some(image) => image_layer(image, words, position, alpha, None, inherited, screen_scale),
        None if inherited.is_some() && words[4] as i16 > 0 && words[5] as i16 > 0 => {
            Err(FormatError("scaled solid child rendering is not verified"))
        }
        None => solid_layer(words, position, alpha, screen_scale),
    }
}

/// HASSAKU 0x140033d40 walks the parent chain while inheritance bit 0 is set,
/// then divides the device width by that ancestor's logical width (zero = canvas).
/// Its vertex builders apply this one factor to both axes, before the -0.5 offset.
fn logical_screen_scale(
    scene: &SceneHost,
    object: &SceneObject,
    parent_scale: Option<f32>,
) -> Result<f32, FormatError> {
    if !scene.config.allow_logical_screen_scale {
        return match object.logical_size[0] {
            0 => Ok(1.0),
            width if width == scene.screen_size()[0] => Ok(1.0),
            _ => Err(FormatError("logical screen scaling is not modeled")),
        };
    }
    let factor = if object.flags & 1 != 0
        && let Some(factor) = parent_scale
    {
        factor
    } else {
        let width = object.logical_size[0];
        if width == 0 {
            1.0
        } else {
            scene.screen_size()[0] as f32 / width as f32
        }
    };
    Ok(factor)
}

fn require_unit_projection_scale(factor: f32) -> Result<(), FormatError> {
    if factor == 1.0 {
        Ok(())
    } else {
        Err(FormatError(
            "logical screen scaling of camera projections is not modeled",
        ))
    }
}

/// Queues 2/6 of 0x14003de80/0x140015fc0 for a top-level mode 2/3 object, keyed by its
/// biased depth (`Camera::queue_key`); objects with keys not above 0 are not enqueued.
/// 0x140020340 projects it with camera 0/1 (0x14004ef40), lays out the
/// source rectangle around the origin (0x140024020) and places it at the projected position
/// and scale (0x1400238a0, device factor 1 on the 1280x720 viewport) minus the device's
/// half-pixel offset. The object's own angle rotates its local corners before projection
/// scaling. Inherited attached children reuse the parent projection and origin.
/// Parent rotation is enabled only for the inspected HAROUSE build. Camera roll follows
/// KUNADO 0x140061130/0x140036200; +52 also shifts projection horizontally, while
/// +48 and the copied +52 angle are unused by that vertex transform.
fn projected_layer<'a>(
    scene: &'a SceneHost,
    cameras: Option<&CameraHost>,
    slot: Option<u8>,
    object: &'a SceneObject,
    draw: &DrawState,
    parent: Option<&'a SceneObject>,
) -> Result<Option<(f32, Layer<'a>)>, FormatError> {
    if object.secondary_image.is_some() {
        return Err(FormatError(
            "projected second texture rendering is not verified",
        ));
    }
    let cameras = cameras.ok_or(FormatError("camera projection needs the camera state"))?;
    let words = &draw.words;
    let camera = cameras
        .camera((words[0] - 2) as usize)
        .expect("camera exists");
    let inherited_draw = parent
        .filter(|_| object.flags & 1 != 0)
        .and_then(|p| p.draw.as_ref());
    let key_draw = inherited_draw.unwrap_or(draw);
    let key = camera.queue_key(
        f32::from_bits(key_draw.words[13]),
        f32::from_bits(key_draw.depth_bias),
    );
    if key.is_nan() || key <= 0.0 {
        return Ok(None);
    }
    check(words, true)?;
    if words[0] == 3 && !camera.enabled() {
        return Ok(None);
    }
    if camera.effect() != 0 {
        return Err(FormatError(
            "camera effect targets (0x209c) are not modeled",
        ));
    }
    let camera_roll = truncate(camera.float(14) * 100.0) % 36000;
    let inherited = parent
        .filter(|_| object.flags & 1 != 0)
        .and_then(|p| p.draw.as_ref())
        .map(|d| &d.words);
    let image = object.image.as_ref().or_else(|| {
        parent
            .and_then(|p| p.image.as_ref())
            .filter(|_| words[14] & 0xff00_0000 == 0)
    });
    let Some(image) = image else {
        return Ok(None);
    };
    let projection_words = inherited.unwrap_or(words);
    let world = [11, 12, 13].map(|i| f32::from_bits(projection_words[i]));
    let Some(projection) = cameras
        .project_object(
            (words[0] - 2) as usize,
            world,
            f32::from_bits(projection_words[16]),
            f32::from_bits(projection_words[15]),
        )
        .map_err(FormatError)?
    else {
        return Ok(None);
    };
    // Opacity times the constructor fade factor 256, >> 8; then the depth fade, /255.
    let opacity = if let Some(p) = inherited {
        let (own, parent) = (words[17] as i32, p[17] as i32);
        if own < 0 || parent < 0 {
            return Err(FormatError(
                "negative opacity with parent inheritance is not verified",
            ));
        }
        (words[21]
            .wrapping_mul(p[21])
            .wrapping_mul((own.wrapping_mul(parent) / 255) as u32) as i32)
            >> 16
    } else {
        (words[17].wrapping_mul(words[21]) as i32) >> 8
    };
    let alpha = projection.fade.wrapping_mul(opacity) / 255;
    let [sx, sy, w, h] = [2, 3, 4, 5].map(|i| i64::from(words[i] as i16));
    // 0x140020340 skips v249/v250 <= 0.0; a NaN scale reaches the extent check below.
    if alpha <= 0 || projection.scale <= 0.0 || w <= 0 || h <= 0 {
        return Ok(None);
    }
    let [px, py] = projection.position;
    // 0x140024020 scales the child's local corners about its own origin first.
    // 0x140020708 and 0x1400238a0 then subtract the parent origin/child position
    // offset and apply the projection scale (which includes the parent's XY scale).
    let scale =
        [0, 1].map(|i| projection.scale * inherited.map_or(1.0, |p| f32::from_bits(p[18 + i])));
    if scale.iter().any(|v| *v <= 0.0) {
        return Ok(None);
    }
    let mask = slot.and_then(|slot| scene.mask_on(slot));
    if let Some(mask) = mask {
        check_mask_rect(image, [sx, sy, w, h], mask)?;
    }
    let blend = blend(words, image, i64::from(alpha), mask.is_some())?;
    let blend = if mask.is_none() && draw.texture_subtract != 0 {
        blend.subtract_white()
    } else {
        blend
    };
    let alpha = alpha.min(255) as u32;
    let offset = [0, 1].map(|i| {
        if let Some(p) = inherited {
            // 0x140020708/0x14002070c: signed 16-bit parent origin minus child position.
            f32::from((p[6 + i] as i16).wrapping_sub(words[8 + i] as i16))
        } else {
            0.0
        }
    });
    let origin = [0, 1].map(|i| 0.0 - f32::from(words[6 + i] as i16));
    let local = [0, 1].map(|i| f32::from_bits(words[18 + i]));
    // 0x140024020 rotates the scaled local corners by the object's own angle; 0x1400238a0
    // then subtracts the offset, applies the projection scale, rotates by its +52 argument
    // (the parent's angle for an inherited child, 0 otherwise) and adds the position.
    let parent_angle = inherited.map_or(0, |p| p[20] as i32);
    if parent_angle != 0 && !scene.config.allow_projected_parent_rotation {
        return Err(FormatError(
            "children of a rotated projected parent are not verified",
        ));
    }
    let degrees = words[20] as i32 as f32 / 100.0;
    if degrees != 0.0 || parent_angle != 0 || camera_roll > 0 {
        let corners = if degrees != 0.0 {
            let origin = [words[6] as i16, words[7] as i16].map(i64::from);
            rotated_local(local, origin, [w, h], degrees)
        } else {
            [
                [0.0, 0.0],
                [w as f32, 0.0],
                [0.0, h as f32],
                [w as f32, h as f32],
            ]
            .map(|c| [0, 1].map(|i| (c[i] + origin[i]) * local[i]))
        };
        let corners = corners.map(|c| [0, 1].map(|i| (c[i] - offset[i]) * scale[i]));
        if !corners.as_flattened().iter().all(|v| v.is_finite()) {
            return Err(FormatError("projected object has a non-finite extent"));
        }
        let corners = corners.map(|point| {
            let point = if parent_angle != 0 {
                projected_parent_rotation(point, (f64::from(parent_angle) / 100.0) as f32)
            } else {
                point
            };
            [point[0] + px, point[1] + py]
        });
        if !corners.as_flattened().iter().all(|v| v.is_finite()) {
            return Err(FormatError("projected object has a non-finite extent"));
        }
        let corners = corners.map(|point| {
            let point = if camera_roll > 0 {
                camera_roll_point(
                    point,
                    [camera.float(9) * 0.5, camera.float(10) * 0.5],
                    camera_roll,
                )
            } else {
                point
            };
            point.map(|v| v - 0.5)
        });
        if !corners.as_flattened().iter().all(|v| v.is_finite()) {
            return Err(FormatError("projected object has a non-finite extent"));
        }
        return Ok(Some((
            key,
            Layer::Rotated {
                image,
                rect: [sx, sy, w, h].map(|v| v as f32),
                corners,
                alpha,
                mask,
                blend,
            },
        )));
    }
    let quad = [
        ((origin[0] * local[0] - offset[0]) * scale[0] + px) - 0.5,
        ((origin[1] * local[1] - offset[1]) * scale[1] + py) - 0.5,
        (((w as f32 + origin[0]) * local[0] - offset[0]) * scale[0] + px) - 0.5,
        (((h as f32 + origin[1]) * local[1] - offset[1]) * scale[1] + py) - 0.5,
    ];
    if quad.iter().any(|v| !v.is_finite()) {
        return Err(FormatError("projected object has a non-finite extent"));
    }
    let rect = [sx, sy, w, h];
    let layer = if let Some(mask) = mask {
        Layer::ProjectedMasked {
            image,
            rect,
            quad,
            alpha,
            mask,
            blend,
        }
    } else {
        Layer::Projected {
            image,
            rect,
            quad,
            alpha,
            blend,
        }
    };
    Ok(Some((key, layer)))
}

/// Moves an image layer by a quake offset.
fn shifted(layer: Layer<'_>, by: [i64; 2]) -> Layer<'_> {
    match layer {
        Layer::Image {
            image,
            rect,
            corner,
            alpha,
            mask,
            screen_mask,
            blend,
        } => Layer::Image {
            image,
            rect,
            corner: [corner[0] + by[0], corner[1] + by[1]],
            alpha,
            mask,
            screen_mask,
            blend,
        },
        Layer::Projected {
            image,
            rect,
            quad,
            alpha,
            blend,
        } => {
            let [x, y] = by.map(|v| v as f32);
            Layer::Projected {
                image,
                rect,
                quad: [quad[0] + x, quad[1] + y, quad[2] + x, quad[3] + y],
                alpha,
                blend,
            }
        }
        Layer::ProjectedMasked {
            image,
            rect,
            quad,
            alpha,
            mask,
            blend,
        } => {
            let [x, y] = by.map(|v| v as f32);
            Layer::ProjectedMasked {
                image,
                rect,
                quad: [quad[0] + x, quad[1] + y, quad[2] + x, quad[3] + y],
                alpha,
                mask,
                blend,
            }
        }
        Layer::Rotated {
            image,
            rect,
            corners,
            alpha,
            mask,
            blend,
        } => {
            let [x, y] = by.map(|v| v as f32);
            Layer::Rotated {
                image,
                rect,
                corners: corners.map(|[cx, cy]| [cx + x, cy + y]),
                alpha,
                mask,
                blend,
            }
        }
        Layer::Solid {
            rect: [x, y, w, h],
            color,
            alpha,
            screen_mask,
            blend,
        } => Layer::Solid {
            rect: [x + by[0], y + by[1], w, h],
            color,
            alpha,
            screen_mask,
            blend,
        },
        fade => fade,
    }
}

/// An ordered draw operation with immutable scene resource references.
pub type DrawCommand<'a> = Layer<'a>;
/// Device blending selected during scene preparation.
pub type BlendMode = Blend;

/// Validated logical frame, independent of the rendering device.
pub struct RenderFrame<'a> {
    width: u32,
    height: u32,
    clear: [u8; 4],
    commands: Vec<DrawCommand<'a>>,
    precomposited: Option<RgbaImage>,
}
impl<'a> RenderFrame<'a> {
    pub fn from_precomposited(image: RgbaImage) -> Self {
        Self {
            width: image.width(),
            height: image.height(),
            clear: [0, 0, 0, 255],
            commands: Vec::new(),
            precomposited: Some(image),
        }
    }

    pub fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }
    pub fn clear_color(&self) -> [u8; 4] {
        self.clear
    }
    pub fn commands(&self) -> &[DrawCommand<'a>] {
        &self.commands
    }
    pub fn precomposited(&self) -> Option<&RgbaImage> {
        self.precomposited.as_ref()
    }

    /// A CVNS draw uploads its entire source, even when only one texel is visible.
    pub fn cvns_source_exceeds(&self, max_dimension: u32) -> bool {
        self.commands.iter().any(|layer| match layer {
            Layer::Cvns(draw) => draw.texture().is_some_and(|(image, _)| {
                image.width() > max_dimension || image.height() > max_dimension
            }),
            _ => false,
        })
    }

    /// Executes the shared command queue with the portable rasterizer.
    pub fn render_cpu(&self) -> Result<RgbaImage, FormatError> {
        if let Some(image) = &self.precomposited {
            return Ok(image.clone());
        }
        let size = (u64::from(self.width) * u64::from(self.height))
            .checked_mul(4)
            .ok_or(FormatError("scene surface size overflow"))?;
        if self.width == 0 || self.height == 0 || size > MAX_PAYLOAD as u64 {
            return Err(FormatError("invalid scene surface dimensions"));
        }
        let mut pixels = vec![0; size as usize];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&self.clear);
        }
        for &command in &self.commands {
            draw(&mut pixels, self.width, self.height, command);
        }
        RgbaImage::new(self.width, self.height, pixels)
    }
}

/// Render in script coordinates. Window aspect fitting is a separate desktop policy.
/// Without camera state, projected objects fail explicitly.
pub fn render(scene: &SceneHost, width: u32, height: u32) -> Result<RgbaImage, FormatError> {
    render_scene(scene, None, &[], width, height)
}

/// Render a scene with extra objects and no camera state; see [`render_scene`].
pub fn render_with_objects(
    scene: &SceneHost,
    additional: &[&SceneObject],
    width: u32,
    height: u32,
) -> Result<RgbaImage, FormatError> {
    render_scene(scene, None, additional, width, height)
}

/// Render a scene, optional cameras, and host-supplied objects to an RGBA frame.
///
/// `width` and `height` are logical output pixels. `additional` objects, such as
/// message windows and glyph images, join the stable layer queue before the fade;
/// their input order breaks ties after ordinary slot objects. Projected objects
/// require camera state. Invalid dimensions or unsupported draw state return errors.
// 0x140015fc0 draws camera 0/1's queues 2/6 before the 2D queue 3.
pub fn render_scene(
    scene: &SceneHost,
    cameras: Option<&CameraHost>,
    additional: &[&SceneObject],
    width: u32,
    height: u32,
) -> Result<RgbaImage, FormatError> {
    prepare_scene(scene, cameras, additional, width, height)?.render_cpu()
}

/// Validates and orders scene commands without compositing pixels.
pub fn prepare_scene<'a>(
    scene: &'a SceneHost,
    cameras: Option<&CameraHost>,
    additional: &[&'a SceneObject],
    width: u32,
    height: u32,
) -> Result<RenderFrame<'a>, FormatError> {
    let size = (u64::from(width) * u64::from(height))
        .checked_mul(4)
        .ok_or(FormatError("scene surface size overflow"))?;
    if width == 0 || height == 0 || size > MAX_PAYLOAD as u64 {
        return Err(FormatError("invalid scene surface dimensions"));
    }
    if let Some(movie) = &scene.modal_movie {
        let mut commands = vec![Layer::Image {
            image: movie,
            rect: [0, 0, width.into(), height.into()],
            corner: [0, 0],
            alpha: 255,
            mask: None,
            screen_mask: None,
            blend: Blend::Replace,
        }];
        append_modal(&mut commands, scene, width, height);
        return Ok(RenderFrame {
            width,
            height,
            clear: [0, 0, 0, 255],
            commands,
            precomposited: None,
        });
    }
    if let Some(cvns) = scene.cvns() {
        let mut frame = cvns::prepare(
            cvns,
            scene.clear_enabled(),
            scene.clear().color,
            scene.layer_fade_alpha(),
            additional,
            width,
            height,
        );
        append_modal(&mut frame.commands, scene, width, height);
        return cvns::prepare_gpu(frame);
    }
    // Validate the entire scene before rasterizing. Slot order is the stable tie-breaker.
    let mut entries = Vec::new();
    let mut projected = [Vec::new(), Vec::new()];
    let slots = scene
        .objects()
        .iter()
        .map(|(&slot, object)| (Some(slot), object));
    // Default forward queue traversal: common, previous, then current. Equal keys keep
    // this insertion order (0x14003de80 / 0x14003ddd0). Retained objects have no slot mask.
    let mut objects = Vec::new();
    let particles = (0..4).flat_map(|slot| {
        scene
            .particle_effects()
            .get(&slot)
            .into_iter()
            .flat_map(|effect| {
                effect
                    .particles
                    .iter()
                    .map(|particle| (None, &particle.object, Some(&effect.pool)))
            })
            .chain(
                scene
                    .collision_effects()
                    .get(&slot)
                    .into_iter()
                    .flat_map(|effect| {
                        effect
                            .particles
                            .iter()
                            .map(|particle| (None, &particle.object, Some(&effect.pool)))
                    }),
            )
            .chain(
                scene
                    .fragment_effects()
                    .get(&slot)
                    .into_iter()
                    .filter(|effect| effect.pool.shown)
                    .flat_map(|effect| {
                        std::iter::once((None, &effect.pool, None)).chain(
                            effect
                                .fragments
                                .iter()
                                .map(|fragment| (None, &fragment.object, Some(&effect.pool))),
                        )
                    }),
            )
            .chain(
                scene
                    .legacy_flakes
                    .get(&slot)
                    .into_iter()
                    .flat_map(|effect| {
                        effect
                            .particles
                            .iter()
                            .map(|p| (None, &p.object, Some(&effect.pool)))
                    }),
            )
            .chain(
                scene
                    .rain_effects
                    .get(&slot)
                    .into_iter()
                    .flat_map(|effect| {
                        effect
                            .particles
                            .iter()
                            .map(|p| (None, &p.object, Some(&effect.pool)))
                    }),
            )
    });
    let sprites = scene
        .legacy_effects()
        .values()
        .flat_map(|effect| match effect {
            crate::render::scene::effects::LegacyEffect::Sprites(sprites) => {
                sprites.objects.as_slice()
            }
            crate::render::scene::effects::LegacyEffect::Curtain(curtain) => {
                std::slice::from_ref(&curtain.background)
            }
            _ => &[],
        });
    let all_objects = slots
        .map(|(slot, object)| (slot, object, None, false))
        .chain(particles.map(|(slot, object, parent)| (slot, object, parent, false)))
        .chain(sprites.map(|object| (None, object, None, false)))
        .chain(additional.iter().map(|&object| (None, object, None, true)));
    type QueuedObject<'a> = (Option<u8>, &'a SceneObject, bool, Option<&'a SceneObject>);
    fn collect<'a>(
        out: &mut Vec<QueuedObject<'a>>,
        slot: Option<u8>,
        object: &'a SceneObject,
        additional: bool,
        parent: Option<&'a SceneObject>,
    ) -> Result<(), FormatError> {
        if !object.shown {
            return Ok(());
        }
        if let Some(effect) = object.special_effect.as_ref().filter(|e| e.words[0] != 0) {
            effect.validate_live(
                object
                    .draw
                    .as_ref()
                    .ok_or(FormatError("object effect has no draw state"))?,
            )?;
            // Active effects queue only their independent list (0x14003de80).
            for child in &effect.children {
                collect(out, None, child, additional, Some(object))?;
            }
        } else {
            if let Some(change) = &object.change {
                collect(out, None, &change.common, additional, None)?;
                collect(out, None, &change.previous, additional, None)?;
            }
            out.push((slot, object, additional, parent));
        }
        Ok(())
    }
    for (slot, object, parent, additional_object) in all_objects {
        collect(&mut objects, slot, object, additional_object, parent)?;
    }
    for (slot, object, additional_object, parent) in objects {
        // 0x14003de80 returns early for +6244 == 0; no draw state means +6240 == 0.
        let Some(draw) = object.draw.as_ref().filter(|_| object.shown) else {
            continue;
        };
        let parent_scale = parent
            .map(|p| logical_screen_scale(scene, p, None))
            .transpose()?;
        let screen_scale = logical_screen_scale(scene, object, parent_scale)?;
        if object.secondary_image.is_some() && matches!(draw.words[0], 2 | 3) {
            return Err(FormatError(
                "projected second texture rendering is not verified",
            ));
        }
        let d = &draw.words;
        // 0x1400526b0 offsets slot objects as queue layer 0 and the backend's windows and
        // glyphs as layer 1; 0x14003b420 applies it only with the top-level object's +6248
        // bit 0x100, children included.
        let by = match scene.quake() {
            Some(quake) if parent.map_or(object.flags, |pool| pool.flags) & 0x100 != 0 => {
                quake.offset(additional_object).map(i64::from)
            }
            _ => [0, 0],
        };
        match d[0] {
            2 | 3 => {
                require_unit_projection_scale(screen_scale)?;
                let cameras =
                    cameras.ok_or(FormatError("camera projection needs the camera state"))?;
                let camera = cameras.camera((d[0] - 2) as usize).expect("camera exists");
                let key = camera.queue_key(f32::from_bits(d[13]), f32::from_bits(draw.depth_bias));
                if key.is_nan() || key <= 0.0 || d[0] == 3 && !camera.enabled() {
                    continue;
                }
                let layer = projected_layer(scene, Some(cameras), slot, object, draw, parent)?
                    .map(|(_, l)| shifted(l, by));
                let mut entry = Entry {
                    order: key,
                    layer,
                    children: Vec::new(),
                };
                if object.flags & 0x8000_0000 != 0 {
                    for child in object.children.values().filter(|c| c.shown) {
                        let child_draw = child
                            .draw
                            .as_ref()
                            .ok_or(FormatError("shown child object has no draw state"))?;
                        if child_draw.words[0] != d[0] {
                            continue;
                        }
                        if child.change.is_some() || child.children.values().any(|c| c.shown) {
                            return Err(FormatError(
                                "nested projected children or child image replacement is not verified",
                            ));
                        }
                        require_unit_projection_scale(logical_screen_scale(
                            scene,
                            child,
                            Some(screen_scale),
                        )?)?;
                        // Bound this implementation to the observed inherited, attached image path.
                        if child.flags & 3 != 3 {
                            return Err(FormatError(
                                "independent projected children are not verified",
                            ));
                        }
                        let child_depth = f32::from_bits(child_draw.depth_bias)
                            + f32::from_bits(child_draw.words[13]);
                        let child_key = key + child_depth;
                        if !child_key.is_finite() {
                            return Err(FormatError("projected child has a non-finite queue key"));
                        }
                        if let Some((_, layer)) = projected_layer(
                            scene,
                            Some(cameras),
                            None,
                            child,
                            child_draw,
                            Some(object),
                        )? {
                            entry.children.push((child_key, shifted(layer, by)));
                        }
                    }
                }
                projected[(d[0] - 2) as usize].push(entry);
                continue;
            }
            _ => {}
        }
        check_screen(d, scene.config.allow_screen_coordinates_one)?;
        let position = [d[8] as i32, d[9] as i32].map(i64::from);
        let mask = slot.and_then(|slot| scene.mask_on(slot));
        let layer = match object
            .image
            .as_ref()
            .or_else(|| parent.and_then(|pool| pool.image.as_ref()))
        {
            Some(image) => image_layer(
                image,
                d,
                position,
                i64::from((d[17].wrapping_mul(d[21]) as i32) >> 8),
                mask,
                None,
                screen_scale,
            )?,
            None => solid_layer(
                d,
                position,
                i64::from((d[17].wrapping_mul(d[21]) as i32) >> 8),
                screen_scale,
            )?,
        }
        .map(|layer| texture_operation(layer, draw.texture_subtract != 0))
        .map(|layer| screen_mask(layer, object, None))
        .transpose()?
        .map(|layer| shifted(layer, by));
        let mut entry = Entry {
            order: order(d),
            layer,
            children: Vec::new(),
        };
        let mut independent = Vec::new();
        // Children are visited only once 0x2022 has set the parent's bit 31.
        if object.flags & 0x8000_0000 != 0 {
            for child in object.children.values().filter(|child| child.shown) {
                if child.change.is_some() {
                    return Err(FormatError(
                        "image replacement transition rendering is not implemented",
                    ));
                }
                let words = &child
                    .draw
                    .as_ref()
                    .ok_or(FormatError("shown child object has no draw state"))?
                    .words;
                if words[0] != d[0] || order(words) < 0.0 {
                    continue;
                }
                let child_scale = logical_screen_scale(scene, child, Some(screen_scale))?;
                check_screen(words, scene.config.allow_screen_coordinates_one)?;
                let Some(layer) = child_layer(object, d, child, words, child_scale)? else {
                    continue;
                };
                let layer = texture_operation(
                    layer,
                    child.draw.as_ref().expect("validated").texture_subtract != 0,
                );
                let layer = shifted(screen_mask(layer, child, Some(object))?, by);
                if child.flags & 2 != 0 {
                    entry.children.push((order(words), layer));
                } else {
                    independent.push(Entry {
                        order: order(words),
                        layer: Some(layer),
                        children: Vec::new(),
                    });
                }
            }
        }
        entries.push(entry);
        entries.extend(independent);
    }
    // Attached strips follow ordinary slots, then the fade (0x140015da0).
    if let Some(wipe) = scene.strip_wipe() {
        for object in std::iter::once(&wipe.object).chain(wipe.strips.iter().map(|s| &s.object)) {
            if !object.shown {
                continue;
            }
            let Some(draw) = &object.draw else {
                continue;
            };
            let d = &draw.words;
            let mut plain = *d;
            plain[14] = 0;
            check(&plain, false)?;
            if d[0] != 0 || d[1] != 1 || d[18..20] != [1.0f32.to_bits(); 2] || d[20] != 0 {
                return Err(FormatError("unsupported strip transform or blend mode"));
            }
            let [w, h] = [d[4] as i16, d[5] as i16].map(i64::from);
            if w <= 0 || h <= 0 {
                continue;
            }
            let [left, top] = [8, 9].map(|i| i64::from(d[i] as i32));
            let [b, g, r, a] = d[14].to_le_bytes();
            entries.push(Entry {
                order: order(d),
                layer: Some(Layer::Solid {
                    rect: [left, top, w, h],
                    color: [r, g, b],
                    alpha: u32::from(a),
                    screen_mask: None,
                    blend: Blend::Alpha,
                }),
                children: Vec::new(),
            });
        }
    }
    // The engine enqueues the fade after ordinary object slots (0x140015da0).
    if let Some(fade) = scene.fade().current() {
        // PURIRING 0x42ab20 creates a screen-sized solid at (0,0), with the
        // constructor's quake flag set. 0x407b10 enqueues it as a slot object;
        // 0x407c90 / 0x42bb90 apply that queue's offset without expanding it.
        let [x, y] = scene.quake().map_or([0, 0], |quake| quake.offset(false));
        let layer = if [x, y] == [0, 0] {
            Layer::Fade(fade)
        } else {
            let [b, g, r, _] = fade.color.to_le_bytes();
            Layer::Solid {
                rect: [
                    i64::from(x),
                    i64::from(y),
                    i64::from(width),
                    i64::from(height),
                ],
                color: [r, g, b],
                alpha: fade.opacity.clamp(0, 255) as u32,
                screen_mask: None,
                blend: Blend::Alpha,
            }
        };
        entries.push(Entry {
            order: fade.order as f32,
            layer: Some(layer),
            children: Vec::new(),
        });
    }
    // 0x14003ddd0 inserts after equal keys, with larger orders first; the traversal
    // 0x14003dc40 drains an entry's sublist right after the entry itself.
    entries.sort_by(|a, b| b.order.total_cmp(&a.order));
    for queue in &mut projected {
        queue.sort_by(|a, b| b.order.total_cmp(&a.order));
    }
    let mut world = Vec::new();
    // cmvs-20070119 legacy effect meshes: queue 1 (no blending) then queue 5, each from the
    // farthest object (0x407c90 / 0x417290 insert by descending view distance).
    let mut opaque = Vec::new();
    if !scene.legacy_effects().is_empty() {
        let cameras = cameras.ok_or(FormatError("legacy effect meshes need the device view"))?;
        let view = cameras.view(0).expect("view exists");
        let projection = view.projection([width, height]).map_err(FormatError)?;
        let eye = [view.words[0], view.words[1], view.words[2]].map(f32::from_bits);
        for effect in scene.legacy_effects().values() {
            for quad in effect.quads() {
                let distance = quad
                    .position
                    .iter()
                    .zip(eye)
                    .map(|(p, e)| (p - e) * (p - e))
                    .sum::<f32>()
                    .sqrt();
                let mut layers = Vec::new();
                tessellate_world_quad(&quad, &projection, &mut layers);
                let entry = Entry {
                    order: distance,
                    layer: None,
                    children: layers.into_iter().map(|layer| (0.0, layer)).collect(),
                };
                if !quad.late {
                    opaque.push(entry);
                } else {
                    world.push(entry);
                }
            }
        }
    }
    opaque.sort_by(|a, b| b.order.total_cmp(&a.order));
    for effect in scene.falling_effects().values() {
        let Some(image) = &effect.image else { continue };
        let view = cameras
            .ok_or(FormatError("world billboards need the device view"))?
            .view(0)
            .expect("view exists");
        let eye = [view.words[0], view.words[1], view.words[2]].map(f32::from_bits);
        for particle in &effect.particles {
            if particle.opacity == 0 {
                continue;
            }
            let position = particle.position();
            let Some(quad) = view
                .billboard(position, [0.1, 0.1], [width, height])
                .map_err(FormatError)?
            else {
                continue;
            };
            let distance = ((position[1] - eye[1]).powi(2)
                + (position[0] - eye[0]).powi(2)
                + (position[2] - eye[2]).powi(2))
            .sqrt();
            world.push(Entry {
                order: distance,
                layer: Some(Layer::Billboard {
                    image,
                    quad,
                    alpha: particle.opacity,
                }),
                children: Vec::new(),
            });
        }
    }
    for effect in scene.legacy_effects().values() {
        let crate::render::scene::effects::LegacyEffect::Magic(magic) = effect else {
            continue;
        };
        let view = cameras
            .ok_or(FormatError("magic sparks need the device view"))?
            .view(0)
            .expect("view exists");
        let eye = [view.words[0], view.words[1], view.words[2]].map(f32::from_bits);
        for spark in &magic.sparks {
            if spark.alpha == 0 {
                continue;
            }
            let position = spark.xyz.map(f32::from_bits);
            let Some(quad) = view
                .billboard(position, [0.1, 0.1], [width, height])
                .map_err(FormatError)?
            else {
                continue;
            };
            let distance = position
                .iter()
                .zip(eye)
                .map(|(p, e)| (p - e) * (p - e))
                .sum::<f32>()
                .sqrt();
            let image = &magic.spark_image;
            world.push(Entry {
                order: distance,
                layer: Some(Layer::Projected {
                    image,
                    rect: [
                        0,
                        0,
                        i64::from(image.pixels.width()),
                        i64::from(image.pixels.height()),
                    ],
                    quad,
                    alpha: spark.alpha,
                    blend: Blend::Additive,
                }),
                children: Vec::new(),
            });
        }
    }
    world.sort_by(|a, b| b.order.total_cmp(&a.order));
    let mut commands = Vec::new();
    for mut entry in projected
        .into_iter()
        .flatten()
        .chain(opaque)
        .chain(world)
        .chain(entries)
    {
        entry.children.sort_by(|a, b| b.0.total_cmp(&a.0));
        let layers = entry
            .layer
            .into_iter()
            .chain(entry.children.into_iter().map(|(_, layer)| layer));
        for layer in layers {
            commands.push(layer);
        }
    }
    append_modal(&mut commands, scene, width, height);
    Ok(RenderFrame {
        width,
        height,
        clear: scene.clear().rgba(),
        commands,
        precomposited: None,
    })
}

fn append_modal<'a>(commands: &mut Vec<Layer<'a>>, scene: &'a SceneHost, width: u32, height: u32) {
    if let Some(([x, y, w, h], image)) = &scene.modal_panel {
        commands.push(Layer::Solid {
            rect: [0, 0, i64::from(width), i64::from(height)],
            color: [8, 11, 18],
            alpha: 144,
            screen_mask: None,
            blend: Blend::Alpha,
        });
        commands.push(Layer::Projected {
            image,
            rect: [
                0,
                0,
                i64::from(image.pixels.width()),
                i64::from(image.pixels.height()),
            ],
            quad: [*x, *y, x + w, y + h].map(|v| v as f32 - 0.5),
            alpha: 255,
            blend: Blend::Replace,
        });
    }
}

/// One target pixel under the device blend state, with straight 8-bit source values.
fn put(target: &mut [u8], source: [u8; 3], alpha: u32, blend: Blend) {
    let alpha = alpha.min(255);
    let source = if matches!(
        blend,
        Blend::BlackReplace | Blend::BlackAlpha | Blend::BlackAdditive
    ) {
        [0; 3]
    } else {
        source
    };
    for c in 0..3 {
        let (s, t) = (u32::from(source[c]), u32::from(target[c]));
        target[c] = match blend {
            Blend::Replace | Blend::BlackReplace => source[c],
            Blend::Alpha | Blend::BlackAlpha => ((s * alpha + t * (255 - alpha) + 127) / 255) as u8,
            Blend::Additive | Blend::BlackAdditive => (t + (s * alpha + 127) / 255).min(255) as u8,
        };
    }
}

fn transition_alpha(mask: &MaskTransition, [tx, ty]: [f32; 2], alpha: u32) -> u32 {
    // Like the shared GPU shader, point-sample the mask at floor(source UV).
    let mw = i64::from(mask.mask.pixels.width());
    let mh = i64::from(mask.mask.pixels.height());
    let mx = ((tx + 0.5).floor() as i64).clamp(0, mw - 1);
    let my = ((ty + 0.5).floor() as i64).clamp(0, mh - 1);
    let green = mask.mask.pixels.pixels()[((my * mw + mx) * 4 + 1) as usize];
    (alpha as f32 * mask.coverage(green)).round() as u32
}

/// Bilinear sampling (cmvs.cfg TEXTURE_MIN/MAG_FILTER = 1 selects D3DTEXF_LINEAR in
/// 0x1400220e0) with clamped addressing over the whole image, modulated by the vertex alpha.
/// Pixels whose centers lie in [left, right) × [top, bottom) are covered. Texture tiling
/// seams, power-of-two padding and the device's sub-texel precision are not modeled, so
/// scaled output approximates the original; at unit scale on whole pixels it copies texels.
fn draw_projected<const WRAP: bool>(
    pixels: &mut [u8],
    [width, height]: [u32; 2],
    image: &ObjectImage,
    [sx, sy, w, h]: [i64; 4],
    [left, top, right, bottom]: [f32; 4],
    opacity: u32,
    shading: (Blend, Option<&MaskTransition>),
) {
    let (blend, mask) = shading;
    let step = [w as f32 / (right - left), h as f32 / (bottom - top)];
    let span = |from: f32, to: f32, limit: u32| {
        let limit = limit as f32;
        (
            from.ceil().clamp(0.0, limit) as i64,
            to.ceil().clamp(0.0, limit) as i64,
        )
    };
    let (x0, x1) = span(left, right, width);
    let (y0, y1) = span(top, bottom, height);
    for y in y0..y1 {
        let ty = sy as f32 + (y as f32 - top) * step[1] - 0.5;
        for x in x0..x1 {
            let tx = sx as f32 + (x as f32 - left) * step[0] - 0.5;
            let texel = bilinear_address::<WRAP>(image, tx, ty);
            let alpha = (u32::from(texel[3]) * opacity + 127) / 255;
            let alpha = mask.map_or(alpha, |mask| transition_alpha(mask, [tx, ty], alpha));
            let dst = ((y * i64::from(width) + x) * 4) as usize;
            put(
                &mut pixels[dst..dst + 3],
                [texel[0], texel[1], texel[2]],
                alpha,
                blend,
            );
        }
    }
}

/// Clamped bilinear sample at texel-space coordinates whose texel centers are integers.
fn bilinear(image: &ObjectImage, tx: f32, ty: f32) -> [u8; 4] {
    bilinear_address::<false>(image, tx, ty)
}

fn bilinear_address<const WRAP: bool>(image: &ObjectImage, tx: f32, ty: f32) -> [u8; 4] {
    let size = [image.pixels.width(), image.pixels.height()].map(i64::from);
    let texels = image.pixels.pixels();
    let [wx, wy] = [tx - tx.floor(), ty - ty.floor()];
    let address = |index: i64, size: i64| {
        if WRAP {
            index.rem_euclid(size)
        } else {
            index.clamp(0, size - 1)
        }
    };
    let rows = [ty.floor() as i64, ty.floor() as i64 + 1].map(|r| address(r, size[1]));
    let cols = [tx.floor() as i64, tx.floor() as i64 + 1].map(|c| address(c, size[0]));
    let texel =
        |row: i64, col: i64, c: usize| f32::from(texels[((row * size[0] + col) * 4) as usize + c]);
    std::array::from_fn(|c| {
        let upper = texel(rows[0], cols[0], c) * (1.0 - wx) + texel(rows[0], cols[1], c) * wx;
        let lower = texel(rows[1], cols[0], c) * (1.0 - wx) + texel(rows[1], cols[1], c) * wx;
        (upper * (1.0 - wy) + lower * wy).round().clamp(0.0, 255.0) as u8
    })
}

/// A rotated quad as the strip triangles (0, 1, 2) and (1, 3, 2) with affine texture
/// coordinates and bilinear sampling. Pixel centers on an edge follow a top-left rule, so
/// the shared diagonal is covered once and an axis-aligned quad covers the same pixels as
/// `draw_projected`. Device rasterization precision is not modeled.
fn draw_rotated(
    pixels: &mut [u8],
    [width, height]: [u32; 2],
    image: &ObjectImage,
    [sx, sy, w, h]: [f32; 4],
    corners: [[f32; 2]; 4],
    opacity: u32,
    (blend, mask): (Blend, Option<&MaskTransition>),
) {
    let [u0, v0, u1, v1] = [sx, sy, sx + w, sy + h].map(f64::from);
    let texture = [[u0, v0], [u1, v0], [u0, v1], [u1, v1]];
    let point = corners.map(|[x, y]| [f64::from(x), f64::from(y)]);
    for triangle in [[0, 1, 2], [1, 3, 2]] {
        let mut p = triangle.map(|i| point[i]);
        let mut t = triangle.map(|i| texture[i]);
        let edge = |a: [f64; 2], b: [f64; 2], q: [f64; 2]| {
            (b[0] - a[0]) * (q[1] - a[1]) - (b[1] - a[1]) * (q[0] - a[0])
        };
        let mut area = edge(p[0], p[1], p[2]);
        if area == 0.0 {
            continue;
        }
        if area < 0.0 {
            p.swap(1, 2);
            t.swap(1, 2);
            area = -area;
        }
        // With y down and a positive area, top edges point right and left edges point up.
        let top_left = |a: [f64; 2], b: [f64; 2]| b[1] < a[1] || (b[1] == a[1] && b[0] > a[0]);
        let edges = [(1, 2), (2, 0), (0, 1)];
        let bound = |axis: usize, limit: u32| {
            let values = p.map(|v| v[axis]);
            let low = values.iter().copied().fold(f64::INFINITY, f64::min);
            let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (
                low.floor().clamp(0.0, f64::from(limit)) as i64,
                (high.ceil() + 1.0).clamp(0.0, f64::from(limit)) as i64,
            )
        };
        let (x0, x1) = bound(0, width);
        let (y0, y1) = bound(1, height);
        for y in y0..y1 {
            for x in x0..x1 {
                let q = [x as f64, y as f64];
                let weights = edges.map(|(a, b)| edge(p[a], p[b], q));
                let inside = edges
                    .iter()
                    .zip(weights)
                    .all(|(&(a, b), e)| e > 0.0 || (e == 0.0 && top_left(p[a], p[b])));
                if !inside {
                    continue;
                }
                // weights[i] is opposite vertex i.
                let [tx, ty] = [0, 1].map(|axis| {
                    let sum: f64 = (0..3).map(|i| weights[i] * t[i][axis]).sum();
                    (sum / area) as f32 - 0.5
                });
                let texel = bilinear(image, tx, ty);
                let alpha = (u32::from(texel[3]) * opacity + 127) / 255;
                let alpha = mask.map_or(alpha, |mask| transition_alpha(mask, [tx, ty], alpha));
                let dst = ((y * i64::from(width) + x) * 4) as usize;
                put(
                    &mut pixels[dst..dst + 3],
                    [texel[0], texel[1], texel[2]],
                    alpha,
                    blend,
                );
            }
        }
    }
}

/// A world-space quad of the old 3D queues as device-space `Rotated` cells. The device
/// interpolates texture coordinates perspective-correctly and clips at the near plane; here
/// the quad is subdivided in world space until each cell is small on screen and shallow in
/// depth, so affine cells stay within a fraction of a pixel. Cells crossing the near plane
/// are subdivided further and dropped at the depth limit; cells beyond the far plane are
/// dropped. Cells keep fractional texel sub-rectangles, so magnified textures split into
/// cells smaller than a texel stay covered; they sample with clamped addressing, whereas
/// the device's 3D stage wraps.
fn tessellate_world_quad<'a>(
    quad: &crate::render::scene::effects::WorldQuad<'a>,
    projection: &crate::render::camera::ViewProjection,
    out: &mut Vec<Layer<'a>>,
) {
    use crate::render::camera::ViewProjection;
    let size = [quad.image.pixels.width(), quad.image.pixels.height()].map(|v| v as f32);
    let lerp = |a: [f32; 3], b: [f32; 3], t: f32| std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t);
    let world = |u: f32, v: f32| {
        let [tl, tr, bl, br] = quad.corners;
        lerp(lerp(tl, tr, u), lerp(bl, br, u), v)
    };
    #[allow(clippy::too_many_arguments)]
    fn cell<'a>(
        quad: &crate::render::scene::effects::WorldQuad<'a>,
        projection: &ViewProjection,
        world: &dyn Fn(f32, f32) -> [f32; 3],
        size: [f32; 2],
        [u0, v0, u1, v1]: [f32; 4],
        depth: u32,
        out: &mut Vec<Layer<'a>>,
    ) {
        let corners = [[u0, v0], [u1, v0], [u0, v1], [u1, v1]];
        let view = corners.map(|[u, v]| projection.view(world(u, v)));
        // Offscreen cells near the eye can project to enormous rectangles. Splitting
        // those invisible cells to the depth limit creates hundreds of thousands of
        // draws; homogeneous side-plane rejection preserves every visible cell.
        if projection.outside_sides(&view) {
            return;
        }
        let near = view.iter().filter(|p| p[2] < ViewProjection::NEAR).count();
        if view.iter().all(|p| p[2] >= ViewProjection::FAR) || near == 4 && depth > 2 {
            return;
        }
        let screen = view.map(|p| projection.screen(p));
        let extent = screen
            .iter()
            .flat_map(|a| {
                screen
                    .iter()
                    .map(move |b| (a[0] - b[0]).abs().max((a[1] - b[1]).abs()))
            })
            .fold(0.0f32, f32::max);
        let zs = view.map(|p| p[2]);
        let (low, high) = zs
            .iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(l, h), &z| {
                (l.min(z), h.max(z))
            });
        let fine = near == 0 && extent <= 48.0 && high <= low * 1.08;
        if !fine && depth < 9 {
            let (um, vm) = ((u0 + u1) * 0.5, (v0 + v1) * 0.5);
            for rect in [
                [u0, v0, um, vm],
                [um, v0, u1, vm],
                [u0, vm, um, v1],
                [um, vm, u1, v1],
            ] {
                cell(quad, projection, world, size, rect, depth + 1, out);
            }
            return;
        }
        if near != 0 || !screen.iter().flatten().all(|v| v.is_finite()) {
            return;
        }
        let [left, top, right, bottom] = quad.uv;
        let [x0, x1] = [u0, u1].map(|u| (left + u * (right - left)) * size[0]);
        let [y0, y1] = [v0, v1].map(|v| (top + v * (bottom - top)) * size[1]);
        if ![x0, x1, y0, y1].iter().all(|v| v.is_finite()) {
            return;
        }
        out.push(Layer::Rotated {
            image: quad.image,
            rect: [x0, y0, x1 - x0, y1 - y0],
            corners: screen,
            alpha: quad.alpha,
            mask: None,
            blend: quad.blend,
        });
    }
    cell(quad, projection, &world, size, [0.0, 0.0, 1.0, 1.0], 0, out);
}

/// 0x140020340 mode 4 maps the second texture over the device viewport.
/// 0x140030a70 copies its green channel into texture alpha; RGB stays primary.
/// REALIVE 0x14004e3e0 inherits this texture independently of the primary image.
fn screen_mask<'a>(
    mut layer: Layer<'a>,
    object: &'a SceneObject,
    parent: Option<&'a SceneObject>,
) -> Result<Layer<'a>, FormatError> {
    let inherited = parent.filter(|_| object.flags & 1 != 0);
    let draw = inherited
        .and_then(|p| p.draw.as_ref())
        .or(object.draw.as_ref());
    let texture = object.secondary_image.as_ref().or_else(|| {
        inherited
            .filter(|_| draw.is_some_and(|d| d.texture_mode == 4))
            .and_then(|p| p.secondary_image.as_ref())
    });
    if let Some(texture) = texture {
        if draw.is_none_or(|d| d.texture_mode != 4) {
            return Err(FormatError("second texture mapping mode is not verified"));
        }
        match &mut layer {
            Layer::Image {
                screen_mask,
                mask: None,
                blend,
                ..
            }
            | Layer::Solid {
                screen_mask, blend, ..
            } => {
                *screen_mask = Some(texture);
                *blend = blend.alpha();
            }
            _ => {
                return Err(FormatError(
                    "second texture on transformed or masked object is not verified",
                ));
            }
        }
    }
    Ok(layer)
}

fn screen_mask_alpha(
    texture: &ObjectImage,
    [width, height]: [u32; 2],
    [x, y]: [i64; 2],
    alpha: u32,
) -> u32 {
    let tx = x as f32 * texture.pixels.width() as f32 / width as f32 - 0.5;
    let ty = y as f32 * texture.pixels.height() as f32 / height as f32 - 0.5;
    (alpha * u32::from(bilinear(texture, tx, ty)[1]) + 127) / 255
}

fn draw(pixels: &mut [u8], width: u32, height: u32, layer: Layer<'_>) {
    let (image, [sx, sy, w, h], [left, top], opacity, mask, screen_mask, blend) = match layer {
        Layer::Cvns(draw) => {
            draw.render(pixels, width);
            return;
        }
        Layer::Billboard { image, quad, alpha } => {
            draw_projected::<true>(
                pixels,
                [width, height],
                image,
                [
                    0,
                    0,
                    i64::from(image.pixels.width()),
                    i64::from(image.pixels.height()),
                ],
                quad,
                alpha,
                (Blend::Alpha, None),
            );
            return;
        }
        Layer::Image {
            image,
            rect,
            corner,
            alpha,
            mask,
            screen_mask,
            blend,
        } => (image, rect, corner, alpha, mask, screen_mask, blend),
        Layer::Projected {
            image,
            rect,
            quad,
            alpha,
            blend,
        } => {
            draw_projected::<false>(
                pixels,
                [width, height],
                image,
                rect,
                quad,
                alpha,
                (blend, None),
            );
            return;
        }
        Layer::ProjectedMasked {
            image,
            rect,
            quad,
            alpha,
            mask,
            blend,
        } => {
            draw_projected::<false>(
                pixels,
                [width, height],
                image,
                rect,
                quad,
                alpha,
                (blend, Some(mask)),
            );
            return;
        }
        Layer::Rotated {
            image,
            rect,
            corners,
            alpha,
            mask,
            blend,
        } => {
            draw_rotated(
                pixels,
                [width, height],
                image,
                rect,
                corners,
                alpha,
                (blend, mask),
            );
            return;
        }
        Layer::Solid {
            rect: [left, top, w, h],
            color,
            alpha,
            screen_mask,
            blend,
        } => {
            for y in top.max(0)..(top + h).min(i64::from(height)) {
                for x in left.max(0)..(left + w).min(i64::from(width)) {
                    let alpha = screen_mask.map_or(alpha, |texture| {
                        screen_mask_alpha(texture, [width, height], [x, y], alpha)
                    });
                    let dst = ((y * i64::from(width) + x) * 4) as usize;
                    put(&mut pixels[dst..dst + 3], color, alpha, blend);
                }
            }
            return;
        }
        Layer::Fade(fade) => {
            let [b, g, r, _] = fade.color.to_le_bytes();
            let alpha = fade.opacity.clamp(0, 255) as u32;
            for p in pixels.as_chunks_mut::<4>().0 {
                for (c, source) in [r, g, b].iter().enumerate() {
                    p[c] = ((u32::from(*source) * alpha + u32::from(p[c]) * (255 - alpha) + 127)
                        / 255) as u8;
                }
            }
            return;
        }
    };
    if mask.is_none() && screen_mask.is_none() && matches!(blend, Blend::Replace | Blend::Alpha) {
        let (x0, x1) = (left.max(0), (left + w).min(i64::from(width)));
        let (y0, y1) = (top.max(0), (top + h).min(i64::from(height)));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let source_x = sx + x0 - left;
        let source_y = sy + y0 - top;
        let columns = (x1 - x0) as usize;
        let source_width = i64::from(image.pixels.width());
        if source_x >= 0
            && source_x + x1 - x0 <= source_width
            && source_y >= 0
            && source_y + y1 - y0 <= i64::from(image.pixels.height())
        {
            // Contiguous, unscaled rows need no per-pixel coordinate clamp. Keep
            // destination alpha, and bypass blending only for RGB replacement.
            let replace =
                matches!(blend, Blend::Replace) || (opacity == 255 && image.pixels.is_opaque());
            for y in y0..y1 {
                let source_at = ((source_y + y - y0) * source_width + source_x) as usize * 4;
                let target_at = (y * i64::from(width) + x0) as usize * 4;
                let source = &image.pixels.pixels()[source_at..source_at + columns * 4];
                let target = &mut pixels[target_at..target_at + columns * 4];
                let pairs = target
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<4>().0);
                if replace {
                    for (target, source) in pairs {
                        target[..3].copy_from_slice(&source[..3]);
                    }
                } else {
                    for (target, source) in pairs {
                        let alpha = (u32::from(source[3]) * opacity + 127) / 255;
                        put(
                            &mut target[..3],
                            [source[0], source[1], source[2]],
                            alpha,
                            Blend::Alpha,
                        );
                    }
                }
            }
            return;
        }
    }
    // Shader factor per mask green byte; the float result is rounded into the 8-bit alpha,
    // so pixels approximate rather than match the device's blending.
    let shade = mask.map(|mask| {
        let coverage: [f32; 256] = std::array::from_fn(|green| mask.coverage(green as u8));
        (mask.mask.pixels.pixels(), coverage)
    });
    for y in top.max(0)..(top + h).min(i64::from(height)) {
        for x in left.max(0)..(left + w).min(i64::from(width)) {
            // Scene queues set D3DTADDRESS_CLAMP. Preserve the quad and clamp its
            // texture coordinates, including signed origins and oversized source rects.
            let source_x = (sx + x - left).clamp(0, i64::from(image.pixels.width()) - 1);
            let source_y = (sy + y - top).clamp(0, i64::from(image.pixels.height()) - 1);
            let src = ((source_y * i64::from(image.pixels.width()) + source_x) * 4) as usize;
            let dst = ((y * i64::from(width) + x) * 4) as usize;
            let p = &image.pixels.pixels()[src..src + 4];
            let mut alpha = (u32::from(p[3]) * opacity + 127) / 255;
            if let Some((texture, coverage)) = &shade {
                // Same size and coordinates as the image, so the same texel.
                alpha = (alpha as f32 * coverage[usize::from(texture[src + 1])]).round() as u32;
            }
            if let Some(texture) = screen_mask {
                alpha = screen_mask_alpha(texture, [width, height], [x, y], alpha);
            }
            put(&mut pixels[dst..dst + 3], [p[0], p[1], p[2]], alpha, blend);
        }
    }
}

#[cfg(test)]
mod scale_tests {
    #[test]
    fn oversized_world_mesh_culls_invisible_cells_and_preserves_visible_pixels() {
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(512, 512, vec![255; 512 * 512 * 4]).unwrap(),
        };
        let camera = crate::render::camera::CameraHost::default();
        let mut view = camera.view(0).unwrap().clone();
        view.words = [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 90.0].map(f32::to_bits);
        let projection = view.projection([64, 64]).unwrap();
        let mut quad = crate::render::scene::effects::WorldQuad {
            image: &image,
            uv: [0.0, 0.0, 1.0, 1.0],
            corners: [
                [-20.0, 20.0, 1.0],
                [20.0, 20.0, 1.0],
                [-20.0, -20.0, 1.0],
                [20.0, -20.0, 1.0],
            ],
            position: [0.0; 3],
            alpha: 255,
            blend: Blend::Replace,
            late: false,
        };
        let mut layers = Vec::new();
        tessellate_world_quad(&quad, &projection, &mut layers);
        assert!(!layers.is_empty() && layers.len() < 100);
        let frame = RenderFrame {
            width: 64,
            height: 64,
            clear: [0, 0, 0, 255],
            commands: layers,
            precomposited: None,
        };
        assert!(
            frame
                .render_cpu()
                .unwrap()
                .pixels()
                .iter()
                .all(|&v| v == 255)
        );
        for corner in &mut quad.corners {
            corner[0] += 50.0;
        }
        let mut layers = Vec::new();
        tessellate_world_quad(&quad, &projection, &mut layers);
        assert!(layers.is_empty());
    }

    #[test]
    fn world_mesh_uses_the_selected_atlas_tile_after_tessellation() {
        let mut pixels = [255, 0, 0, 255].repeat(64 * 64);
        for y in 16..32 {
            for x in 32..48 {
                pixels[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(64, 64, pixels).unwrap(),
        };
        let camera = crate::render::camera::CameraHost::default();
        let mut view = camera.view(0).unwrap().clone();
        view.words = [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 90.0].map(f32::to_bits);
        let quad = crate::render::scene::effects::WorldQuad {
            image: &image,
            uv: [0.5, 0.25, 0.75, 0.5],
            corners: [
                [-1.0, 1.0, 1.0],
                [1.0, 1.0, 1.0],
                [-1.0, -1.0, 1.0],
                [1.0, -1.0, 1.0],
            ],
            position: [0.0, 0.0, 1.0],
            alpha: 255,
            blend: Blend::Replace,
            late: false,
        };
        let mut layers = Vec::new();
        tessellate_world_quad(&quad, &view.projection([64, 64]).unwrap(), &mut layers);
        assert!(layers.len() > 1);
        for layer in &layers {
            let Layer::Rotated {
                rect: [x, y, w, h], ..
            } = layer
            else {
                panic!("wrong layer");
            };
            assert!(*x >= 32.0 && x + w <= 48.0 && *y >= 16.0 && y + h <= 32.0);
        }
        let frame = RenderFrame {
            width: 64,
            height: 64,
            clear: [0, 0, 0, 255],
            commands: layers,
            precomposited: None,
        };
        let pixels = frame.render_cpu().unwrap();
        assert_eq!(
            &pixels.pixels()[(32 * 64 + 32) * 4..(32 * 64 + 32) * 4 + 4],
            &[0, 255, 0, 255]
        );
    }

    #[test]
    fn world_mesh_cells_smaller_than_a_texel_stay_covered() {
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: false,
            surface: false,
            pixels: RgbaImage::new(1, 1, vec![0, 255, 0, 255]).unwrap(),
        };
        let camera = crate::render::camera::CameraHost::default();
        let mut view = camera.view(0).unwrap().clone();
        view.words = [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 90.0].map(f32::to_bits);
        let quad = crate::render::scene::effects::WorldQuad {
            image: &image,
            uv: [0.0, 0.0, 1.0, 1.0],
            corners: [
                [-1.0, 1.0, 1.0],
                [1.0, 1.0, 1.0],
                [-1.0, -1.0, 1.0],
                [1.0, -1.0, 1.0],
            ],
            position: [0.0, 0.0, 1.0],
            alpha: 255,
            blend: Blend::Replace,
            late: false,
        };
        let mut layers = Vec::new();
        tessellate_world_quad(&quad, &view.projection([64, 64]).unwrap(), &mut layers);
        // The 64-pixel quad splits into cells of half a texel or less.
        assert!(layers.len() >= 4);
        let frame = RenderFrame {
            width: 64,
            height: 64,
            clear: [0, 0, 0, 255],
            commands: layers,
            precomposited: None,
        };
        let pixels = frame.render_cpu().unwrap();
        let green = pixels
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| **p == [0, 255, 0, 255])
            .count();
        assert_eq!(green, 64 * 64);
    }

    #[test]
    fn world_billboard_sampling_wraps_both_texture_edges() {
        let image = crate::render::scene::ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: crate::render::raster::RgbaImage::new(
                2,
                1,
                vec![255, 0, 0, 255, 0, 0, 255, 255],
            )
            .unwrap(),
        };
        let mut pixels = vec![0; 4 * 2 * 4];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        super::draw(
            &mut pixels,
            4,
            2,
            super::Layer::Billboard {
                image: &image,
                quad: [0.0, 0.0, 4.0, 2.0],
                alpha: 255,
            },
        );
        for row in pixels.as_chunks::<16>().0 {
            assert_eq!(
                row,
                &[
                    128, 0, 128, 255, 255, 0, 0, 255, 128, 0, 128, 255, 0, 0, 255, 255
                ]
            );
        }
    }

    use super::*;

    #[test]
    fn unscaled_replacement_rows_preserve_alpha_clipping_and_blend_rules() {
        let size = [5, 3];
        for opaque in [false, true] {
            let source: Vec<_> = (0..6 * 4)
                .flat_map(|i| [i * 7, 255 - i * 3, i * 11, if opaque { 255 } else { i * 9 }])
                .collect();
            let image = ObjectImage {
                name: Vec::new(),
                filter: None,
                alpha: true,
                surface: false,
                pixels: RgbaImage::new(6, 4, source).unwrap(),
            };
            for (rect, corner) in [
                ([0, 0, 6, 4], [0, 0]),
                ([1, 1, 4, 2], [1, 1]),
                ([0, 0, 6, 4], [-2, -1]),
                ([-1, -1, 8, 6], [-1, -1]),
                ([8, 7, 2, 2], [0, 0]),
                ([0, 0, 6, 4], [10, 0]),
            ] {
                for blend in [
                    Blend::Replace,
                    Blend::Alpha,
                    Blend::Additive,
                    Blend::BlackReplace,
                    Blend::BlackAlpha,
                    Blend::BlackAdditive,
                ] {
                    for opacity in [0, 127, 255] {
                        let mut expected: Vec<_> = (0..size[0] * size[1])
                            .flat_map(|i| [30, 50, 70, i as u8 * 13])
                            .collect();
                        let mut actual = expected.clone();
                        let [sx, sy, w, h] = rect;
                        let [left, top] = corner;
                        for y in top.max(0)..(top + h).min(i64::from(size[1])) {
                            for x in left.max(0)..(left + w).min(i64::from(size[0])) {
                                let source_x = (sx + x - left).clamp(0, 5);
                                let source_y = (sy + y - top).clamp(0, 3);
                                let at = (source_y * 6 + source_x) as usize * 4;
                                let pixel = &image.pixels.pixels()[at..at + 4];
                                let alpha = (u32::from(pixel[3]) * opacity + 127) / 255;
                                let dst = (y * i64::from(size[0]) + x) as usize * 4;
                                for c in 0..3 {
                                    let s = if matches!(
                                        blend,
                                        Blend::BlackReplace
                                            | Blend::BlackAlpha
                                            | Blend::BlackAdditive
                                    ) {
                                        0
                                    } else {
                                        u32::from(pixel[c])
                                    };
                                    let t = u32::from(expected[dst + c]);
                                    expected[dst + c] = match blend {
                                        Blend::Replace | Blend::BlackReplace => s as u8,
                                        Blend::Alpha | Blend::BlackAlpha => {
                                            ((s * alpha + t * (255 - alpha) + 127) / 255) as u8
                                        }
                                        Blend::Additive | Blend::BlackAdditive => {
                                            (t + (s * alpha + 127) / 255).min(255) as u8
                                        }
                                    };
                                }
                            }
                        }
                        draw(
                            &mut actual,
                            size[0],
                            size[1],
                            Layer::Image {
                                image: &image,
                                rect,
                                corner,
                                alpha: opacity,
                                mask: None,
                                screen_mask: None,
                                blend,
                            },
                        );
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn source_rectangles_keep_their_extent_and_clamp_texels_on_every_edge() {
        let colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
        ];
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(2, 2, colors.concat()).unwrap(),
        };
        for (rect, position, size, expected) in [
            (
                [-1, -1, 4, 4],
                [0, 0],
                [4, 4],
                vec![0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 3, 3, 2, 2, 3, 3],
            ),
            ([3, 3, 2, 2], [0, 0], [2, 2], vec![3; 4]),
            ([-4, -4, 2, 2], [0, 0], [2, 2], vec![0; 4]),
            ([-1, -1, 4, 4], [-1, -1], [2, 2], vec![0, 1, 2, 3]),
        ] {
            let mut draw = DrawState::default();
            draw.words[2..6].copy_from_slice(&rect.map(|v| v as u32));
            draw.words[8..10].copy_from_slice(&position.map(|v| v as u32));
            let object = SceneObject {
                image: Some(image.clone()),
                draw: Some(draw),
                ..Default::default()
            };
            let scene = SceneHost::default();
            let frame = prepare_scene(&scene, None, &[&object], size[0], size[1]).unwrap();
            let Layer::Image { rect: actual, .. } = &frame.commands()[0] else {
                panic!("unscaled quad")
            };
            assert_eq!(*actual, rect.map(i64::from));
            assert_eq!(
                frame.render_cpu().unwrap().pixels(),
                expected
                    .into_iter()
                    .flat_map(|i| colors[i])
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn transformed_source_rectangles_use_the_same_clamped_sampling() {
        let image = ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            surface: false,
            pixels: RgbaImage::new(
                2,
                2,
                vec![
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
                ],
            )
            .unwrap(),
        };
        let mut words = DrawState::default().words;
        words[2..6].copy_from_slice(&[u32::MAX, u32::MAX, 4, 4]);
        for (scale, rotation) in [(2.0f32, 0), (1.0, 36000)] {
            words[18..20].fill(scale.to_bits());
            words[20] = rotation;
            let layer = image_layer(&image, &words, [0, 0], 255, None, None, 1.0)
                .unwrap()
                .unwrap();
            let side = (4.0 * scale) as u32;
            let mut pixels = vec![0; (side * side * 4) as usize];
            draw(&mut pixels, side, side, layer);
            assert_eq!(&pixels[..3], &[255, 0, 0]);
            assert_eq!(
                &pixels[pixels.len() - 4..pixels.len() - 1],
                &[255, 255, 255]
            );
        }
        let mut cameras = CameraHost::default();
        let mut record = cameras.saved(0);
        record[14..18].copy_from_slice(&3u32.to_le_bytes());
        cameras.restore(0, &record).unwrap();
        words[0] = 2;
        words[20] = 0;
        words[13] = 20.0f32.to_bits();
        words[15] = 20.0f32.to_bits();
        let draw = DrawState {
            words,
            ..Default::default()
        };
        let object = SceneObject {
            image: Some(image),
            draw: Some(draw),
            ..Default::default()
        };
        let scene = SceneHost::default();
        let frame = prepare_scene(&scene, Some(&cameras), &[&object], 1024, 612).unwrap();
        assert_eq!(frame.commands().len(), 1);
        frame.render_cpu().unwrap();
    }

    fn image() -> ObjectImage {
        ObjectImage {
            name: Vec::new(),
            filter: None,
            alpha: true,
            pixels: RgbaImage::new(2, 2, [255, 0, 0, 255].repeat(4)).unwrap(),
            surface: false,
        }
    }

    #[test]
    fn inspected_screen_mode_one_draws_parent_and_inherited_children_after_restore() {
        let mut draw = DrawState::default();
        draw.words[0] = 1;
        draw.words[4..6].fill(1);
        draw.words[8] = 1;
        let mut child_draw = draw.clone();
        child_draw.words[17] = 128;
        let child = SceneObject {
            flags: 3,
            draw: Some(child_draw.clone()),
            ..Default::default()
        };
        // A child with another coordinate mode does not join this parent's queue.
        child_draw.words[0] = 0;
        child_draw.words[8] = 0;
        let different_mode = SceneObject {
            flags: 3,
            draw: Some(child_draw),
            ..Default::default()
        };
        let parent = SceneObject {
            flags: 0x8000_0000,
            image: Some(image()),
            draw: Some(draw),
            children: std::collections::BTreeMap::from([(0, child), (1, different_mode)]),
            ..Default::default()
        };
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20080719")
            .unwrap();
        let mut scene = SceneHost::for_profile(profile);
        scene.restore(
            Default::default(),
            std::collections::BTreeMap::from([(10, parent.clone())]),
            None,
            None,
            None,
            None,
        );
        let frame = render(&scene, 4, 1).unwrap();
        let rgb: Vec<_> = frame
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[..3].to_vec())
            .collect();
        assert_eq!(rgb, [[0, 0, 0], [255, 0, 0], [128, 0, 0], [0, 0, 0]]);
        assert_eq!(scene.object(10).unwrap().draw.as_ref().unwrap().words[0], 1);
        for change in 0..3 {
            let mut unknown = profile.clone();
            match change {
                0 => unknown.id = "uninspected".into(),
                1 => unknown.binaries[0].sha256 = [0; 32],
                _ => unknown.base = Some("uninspected".into()),
            }
            let mut scene = SceneHost::for_profile(&unknown);
            scene.restore(
                Default::default(),
                std::collections::BTreeMap::from([(10, parent.clone())]),
                None,
                None,
                None,
                None,
            );
            assert!(render(&scene, 4, 1).is_err());
        }
        let mut invalid = parent;
        invalid.draw.as_mut().unwrap().words[1] = 3;
        scene.restore(
            Default::default(),
            std::collections::BTreeMap::from([(10, invalid)]),
            None,
            None,
            None,
            None,
        );
        assert!(render(&scene, 4, 1).is_err());
    }

    #[test]
    fn scaled_root_uses_origin_and_half_pixel_quad_and_zero_scale_draws_nothing() {
        let image = image();
        let mut words = DrawState::default().words;
        words[4..8].copy_from_slice(&[2, 2, 1, 1]);
        words[18..20].copy_from_slice(&[1.5f32.to_bits(), 2.0f32.to_bits()]);
        let layer = image_layer(&image, &words, [4, 5], 255, None, None, 1.0)
            .unwrap()
            .unwrap();
        let Layer::Projected { quad, .. } = &layer else {
            panic!("scaled image quad")
        };
        assert_eq!(*quad, [2.0, 2.5, 5.0, 6.5]);
        let mut pixels = vec![0; 8 * 8 * 4];
        draw(&mut pixels, 8, 8, layer);
        assert_eq!(&pixels[(3 * 8 + 2) * 4..(3 * 8 + 2) * 4 + 3], &[255, 0, 0]);
        assert_eq!(&pixels[(3 * 8 + 5) * 4..(3 * 8 + 5) * 4 + 3], &[0, 0, 0]);
        words[18] = 0;
        assert!(
            image_layer(&image, &words, [4, 5], 255, None, None, 1.0)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn hassaku_logical_width_scales_both_axes_and_survives_restore() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20101211")
            .unwrap();
        let mut scene = SceneHost::for_profile(profile);
        scene.set_screen_size(crate::render::viewport::ScreenSize::new([8, 4]).unwrap());
        let mut draw = DrawState::default();
        draw.words[4..6].copy_from_slice(&[12, 6]);
        draw.words[14] = 0xffff_0000;
        // Same 3:2 ratio as the real 1920x1080 object on a 1280x720 canvas.
        // Height is deliberately unrelated: the native factor uses width only.
        let object = SceneObject {
            draw: Some(draw),
            logical_size: [12, 99],
            ..Default::default()
        };
        scene.restore(
            Default::default(),
            std::collections::BTreeMap::from([(29, object.clone())]),
            None,
            None,
            None,
            None,
        );
        let frame = render(&scene, 8, 4).unwrap();
        assert!(
            frame
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [255, 0, 0, 255])
        );
        assert_eq!(scene.object(29), Some(&object));
        for change in 0..3 {
            let mut unknown = profile.clone();
            match change {
                0 => unknown.id = "uninspected".into(),
                1 => {
                    for binary in &mut unknown.binaries {
                        binary.sha256 = [0; 32];
                    }
                }
                _ => unknown.base = Some("uninspected".into()),
            }
            let mut rejected = SceneHost::for_profile(&unknown);
            rejected.set_screen_size(crate::render::viewport::ScreenSize::new([8, 4]).unwrap());
            rejected.restore(
                Default::default(),
                std::collections::BTreeMap::from([(29, object.clone())]),
                None,
                None,
                None,
                None,
            );
            assert!(render(&rejected, 8, 4).is_err());
        }
    }

    #[test]
    fn logical_image_vertices_scale_position_origin_and_extent_before_half_pixel() {
        let image = image();
        let mut words = DrawState::default().words;
        words[4..8].copy_from_slice(&[2, 2, 1, 1]);
        words[18..20].copy_from_slice(&[1.5f32.to_bits(), 2.0f32.to_bits()]);
        let Layer::Projected { quad, .. } =
            image_layer(&image, &words, [4, 5], 255, None, None, 0.5)
                .unwrap()
                .unwrap()
        else {
            panic!("logical quad")
        };
        assert_eq!(quad, [0.75, 1.0, 2.25, 3.0]);
        words[18..20].fill(1.0f32.to_bits());
        words[20] = 9000;
        let Layer::Rotated { corners, .. } =
            image_layer(&image, &words, [4, 5], 255, None, None, 0.5)
                .unwrap()
                .unwrap()
        else {
            panic!("logical rotated quad")
        };
        assert_eq!(corners, [[2.0, 1.5], [2.0, 2.5], [1.0, 1.5], [1.0, 2.5]]);
        // Fractional solid edges use pixel centers, including negative coordinates.
        words[20] = 0;
        let Layer::Solid { rect, .. } = solid_layer(&words, [-1, 3], 255, 0.75).unwrap().unwrap()
        else {
            panic!("logical solid")
        };
        assert_eq!(rect, [-2, 1, 2, 2]);
    }

    #[test]
    fn logical_scale_inheritance_uses_parent_factor_even_with_an_explicit_child_width() {
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20101211")
            .unwrap();
        let mut scene = SceneHost::for_profile(profile);
        scene.set_screen_size(crate::render::viewport::ScreenSize::new([8, 4]).unwrap());
        let mut child = SceneObject {
            logical_size: [4, 1],
            flags: 3,
            ..Default::default()
        };
        assert_eq!(
            logical_screen_scale(&scene, &child, Some(0.5)).unwrap(),
            0.5
        );
        child.flags = 2;
        assert_eq!(
            logical_screen_scale(&scene, &child, Some(0.5)).unwrap(),
            2.0
        );
        child.logical_size[0] = 0;
        assert_eq!(
            logical_screen_scale(&scene, &child, Some(0.5)).unwrap(),
            1.0
        );
        child.flags = 3;
        child.logical_size[0] = 4;
        let mut p = DrawState::default().words;
        p[8..10].copy_from_slice(&[2, 4]);
        let mut c = DrawState::default().words;
        c[4..6].copy_from_slice(&[2, 2]);
        c[8..10].copy_from_slice(&[1, 3]);
        child.image = Some(image());
        let Layer::Projected { quad, .. } =
            child_layer(&SceneObject::default(), &p, &child, &c, 0.5)
                .unwrap()
                .unwrap()
        else {
            panic!("inherited logical quad")
        };
        assert_eq!(quad, [1.0, 3.0, 2.0, 4.0]);
        assert!(require_unit_projection_scale(0.5).is_err());
    }

    #[test]
    fn logical_text_parent_keeps_a_fractional_device_anchor() {
        // As cmvs-font queues a NATSUUTA 0x211c text: an unscaled anchor on a parent with
        // the text's logical size, and inheriting glyph children offset by the padding.
        let profile = crate::profile::Registry::builtin()
            .profile("cmvs-20100314")
            .unwrap();
        let mut scene = SceneHost::for_profile(profile);
        scene.set_screen_size(crate::render::viewport::ScreenSize::new([800, 600]).unwrap());
        let mut p = DrawState::default().words;
        p[8..10].copy_from_slice(&[1, 1]);
        p[18..20].fill(1.0f32.to_bits());
        let parent = SceneObject {
            logical_size: [1280, 960],
            ..SceneObject::default()
        };
        let mut c = DrawState::default().words;
        c[4..6].copy_from_slice(&[2, 2]);
        c[8..10].fill(-2i32 as u32);
        let child = SceneObject {
            image: Some(image()),
            ..SceneObject::default()
        };
        let parent_scale = logical_screen_scale(&scene, &parent, None).unwrap();
        assert_eq!(parent_scale, 0.625);
        let child_scale = logical_screen_scale(&scene, &child, Some(parent_scale)).unwrap();
        let Layer::Projected { quad, .. } = child_layer(&parent, &p, &child, &c, child_scale)
            .unwrap()
            .unwrap()
        else {
            panic!("logical text glyph quad")
        };
        assert_eq!(quad[..2], [-1.125, -1.125]);
    }

    #[test]
    fn logical_mask_scales_geometry_and_keeps_source_space_mask_samples() {
        let image = ObjectImage {
            pixels: RgbaImage::new(2, 1, [255, 0, 0, 255].repeat(2)).unwrap(),
            ..image()
        };
        let mask = MaskTransition {
            put: true,
            slot: 29,
            ramp: 100,
            width: 0,
            elapsed: 50,
            mask: ObjectImage {
                pixels: RgbaImage::new(2, 1, vec![0, 0, 0, 255, 0, 255, 0, 255]).unwrap(),
                ..image.clone()
            },
        };
        let mut words = DrawState::default().words;
        words[4..6].copy_from_slice(&[2, 1]);
        let layer = image_layer(&image, &words, [0, 0], 180, Some(&mask), None, 2.0)
            .unwrap()
            .unwrap();
        let packed = shader::shader_draw(&layer, [4, 2]);
        assert_eq!(packed.flags(), shader::flags::MASK);
        assert_eq!(packed.params[3], 1.0);
        assert_eq!(
            packed.params[8..16],
            [0.0, 0.0, 4.0, 0.0, 0.0, 2.0, 4.0, 2.0]
        );
        assert_eq!(packed.textures[1], Some(&mask.mask.pixels));
        for green in 0..256 {
            assert_eq!(packed.params[24 + green], mask.coverage(green as u8));
        }
        let mut pixels = [0, 0, 0, 255].repeat(8);
        // A transition shader also ignores the ordinary texture subtraction stage.
        draw(&mut pixels, 4, 2, texture_operation(layer, true));
        for y in 0..2 {
            for x in 0..4 {
                let green = if x < 2 { 0 } else { 255 };
                let red = (180.0 * mask.coverage(green)).round() as u8;
                assert_eq!(
                    &pixels[(y * 4 + x) * 4..(y * 4 + x + 1) * 4],
                    &[red, 0, 0, 255]
                );
            }
        }
    }

    #[test]
    fn inherited_scale_keeps_fractional_child_positions_and_axis_products() {
        let mut p = DrawState::default().words;
        p[8..10].copy_from_slice(&[10, 20]);
        p[18..20].copy_from_slice(&[1.5f32.to_bits(), 2.0f32.to_bits()]);
        let mut c = DrawState::default().words;
        c[4..10].copy_from_slice(&[2, 2, 0, 0, 1, 3]);
        c[18] = 2.0f32.to_bits();
        let child = SceneObject {
            image: Some(image()),
            ..SceneObject::default()
        };
        let parent = SceneObject::default();
        let Layer::Projected { quad, .. } =
            child_layer(&parent, &p, &child, &c, 1.0).unwrap().unwrap()
        else {
            panic!("inherited quad")
        };
        // Both positions use parent's X scale; each extent uses its own axis product.
        assert_eq!(quad, [11.0, 24.0, 17.0, 28.0]);
    }

    #[test]
    fn scale_validation_preserves_unverified_solid_and_rotation_barriers() {
        let mut words = DrawState::default().words;
        for scale in [-1.0, f32::NAN, f32::INFINITY] {
            words[18] = scale.to_bits();
            assert!(check(&words, false).is_err());
        }
        words[18] = 1.5f32.to_bits();
        words[4..6].fill(2);
        assert!(check(&words, false).is_ok());
        assert!(solid_layer(&words, [0, 0], 255, 1.0).is_err());
        words[20] = 1;
        assert!(check(&words, false).is_ok());
        assert!(check(&words, true).is_ok());
        words[18] = 1.0f32.to_bits();
        assert!(solid_layer(&words, [0, 0], 255, 1.0).is_err());
    }

    #[test]
    fn camera_roll_rounds_device_positions_before_rotating_and_uses_camera_center() {
        assert_eq!(
            camera_roll_point([5.49, 2.49], [4.0, 2.0], 9000),
            [4.0, 3.0]
        );
        assert_eq!(camera_roll_point([5.5, 2.5], [4.0, 2.0], 9000), [3.0, 4.0]);
        assert_eq!(
            camera_roll_point([-0.5, -0.5], [0.0, 0.0], 9000),
            [0.0, 0.0]
        );
        assert_eq!(
            camera_roll_point([5.0, 3.0], [4.0, 2.0], 4500),
            [4.0, 2.0 + 1.41]
        );
    }

    #[test]
    fn rotation_truncates_corners_to_hundredths_and_samples_the_rotated_quad() {
        // Red then green, rotated 90 degrees about the position (4, 5) with origin (0, 0).
        let image = ObjectImage {
            pixels: RgbaImage::new(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]).unwrap(),
            ..image()
        };
        let mut words = DrawState::default().words;
        words[4..6].copy_from_slice(&[2, 1]);
        words[20] = 9000;
        let layer = image_layer(&image, &words, [4, 5], 255, None, None, 1.0)
            .unwrap()
            .unwrap();
        let Layer::Rotated { corners, .. } = &layer else {
            panic!("rotated quad")
        };
        // cos(270°) ≈ -4.4e-8 truncates away; +x maps to +y on the y-down screen.
        assert_eq!(*corners, [[3.5, 4.5], [3.5, 6.5], [2.5, 4.5], [2.5, 6.5]]);
        let mut pixels = vec![0; 8 * 8 * 4];
        draw(&mut pixels, 8, 8, layer);
        let at = |x: usize, y: usize| &pixels[(y * 8 + x) * 4..(y * 8 + x) * 4 + 3];
        assert_eq!(at(3, 5), &[255, 0, 0]);
        assert_eq!(at(3, 6), &[0, 255, 0]);
        let covered = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[..3] != [0, 0, 0])
            .count();
        assert_eq!(covered, 2);
    }

    #[test]
    fn rotated_mask_and_out_of_range_truncation_stay_explicit() {
        assert_eq!(truncate(f32::NAN), i32::MIN);
        assert_eq!(truncate(3.0e9), i32::MIN);
        assert_eq!(truncate(-1.99), -1);
        let image = image();
        let mut words = DrawState::default().words;
        words[4..6].copy_from_slice(&[2, 2]);
        words[20] = 6000;
        let mask = MaskTransition {
            put: true,
            slot: 0,
            ramp: 0,
            width: 0,
            elapsed: 0,
            mask: image.clone(),
        };
        assert!(image_layer(&image, &words, [0, 0], 255, Some(&mask), None, 1.0).is_err());
        words[18] = 0;
        assert!(
            image_layer(&image, &words, [0, 0], 255, None, None, 1.0)
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod prepared_frame_tests {
    use super::*;

    #[test]
    fn cvns_translucent_layers_truncate_each_write() {
        use crate::render::scene::cvns::{CvnsSprite, CvnsSpriteKind};

        let mut scene = SceneHost::default();
        let sprites = &mut scene.cvns_mut().sprites;
        let solid = |color, alpha| CvnsSprite {
            kind: CvnsSpriteKind::SolidRect { color },
            src_rect: [0, 0, 1, 1],
            alpha,
            ..CvnsSprite::default()
        };
        sprites[64] = Some(solid(0x646464, 256));
        sprites[..64].fill(Some(solid(0, 1)));
        let frame = prepare_scene(&scene, None, &[], 1, 1).unwrap();
        assert_eq!(frame.precomposited().unwrap().pixels(), [36, 36, 36, 255]);
    }

    #[test]
    fn prepared_queue_preserves_equal_layer_order_and_pixel_result() {
        let scene = SceneHost::default();
        let object = |rgb: [u8; 3]| {
            let mut draw = DrawState::default();
            draw.words[4..6].copy_from_slice(&[2, 1]);
            SceneObject {
                image: Some(ObjectImage {
                    name: Vec::new(),
                    filter: None,
                    alpha: true,
                    surface: false,
                    pixels: RgbaImage::new(2, 1, [rgb[0], rgb[1], rgb[2], 255].repeat(2)).unwrap(),
                }),
                draw: Some(draw),
                ..SceneObject::default()
            }
        };
        let red = object([255, 0, 0]);
        let blue = object([0, 0, 255]);
        let frame = prepare_scene(&scene, None, &[&red, &blue], 2, 1).unwrap();
        assert_eq!(frame.dimensions(), [2, 1]);
        assert_eq!(frame.commands().len(), 2);
        let expected: Vec<_> = [0, 0, 255]
            .into_iter()
            .chain([frame.clear_color()[3]])
            .collect();
        assert_eq!(frame.render_cpu().unwrap().pixels(), expected.repeat(2));
        let frame = prepare_scene(&scene, None, &[&blue, &red], 2, 1).unwrap();
        assert_eq!(&frame.render_cpu().unwrap().pixels()[..3], &[255, 0, 0]);
    }

    #[test]
    fn preparation_rejects_bad_dimensions_and_unsupported_scene_before_drawing() {
        let scene = SceneHost::default();
        assert!(prepare_scene(&scene, None, &[], 0, 1).is_err());
        assert!(prepare_scene(&scene, None, &[], u32::MAX, u32::MAX).is_err());
        let mut draw = DrawState::default();
        draw.words[1] = 999;
        let object = SceneObject {
            draw: Some(draw),
            ..SceneObject::default()
        };
        assert!(prepare_scene(&scene, None, &[&object], 2, 1).is_err());
    }
}
