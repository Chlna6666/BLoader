//! Vanilla-style cape thumbnails rendered with a small software 3D pipeline.
//!
//! The model layout, cuboid UV unwrap and cape attachment mirror the launcher
//! skin preview: a standard humanoid built from six textured cuboids plus a
//! 10x16x1 cape panel hung from `(0, 8, -3)` with the Bedrock outer face
//! (atlas rect `(1, 1)-(11, 17)`) facing a viewer behind the player.
//!
//! The local game's `data/skin_packs/vanilla/dummy.png` is loaded as the
//! mannequin source. Its face coverage (alpha) is preserved, while the card
//! renderer normalizes the panels to the DressingRoom thumbnail style: a
//! 1-texel light border around each flat face, with directional side shading.
//!
//! Each thumbnail is rendered at 512x512 with a z-buffered perspective
//! rasterizer and box-filtered down to 256x256 for anti-aliased edges. The
//! dummy frame (color + depth) is cached once; rendering a cape only clones
//! that frame and rasterizes the twelve cape triangles on top.

use image::{ImageFormat, Rgba, RgbaImage};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use crate::config::Config;

const SIZE: usize = 256;
const SUPERSAMPLE: usize = 2;
const RENDER_SIZE: usize = SIZE * SUPERSAMPLE;
const DUMMY_SIZE: (u32, u32) = (64, 64);
const DUMMY_ATLAS: (f32, f32) = (64.0, 64.0);
const CAPE_ATLAS: (f32, f32) = (64.0, 32.0);
const ALPHA_CUTOFF: f32 = 0.04;

// Card camera fitted against the vanilla DressingRoom cape thumbnail. The
// target is the model origin (launcher coordinates: y = -16..16), viewed from
// behind-left at yaw 140 deg, pitch 20 deg, with a slight roll. Focal length
// and principal point are expressed for the 256x256 output canvas.
const CAMERA_YAW_DEG: f32 = 140.005_65;
const CAMERA_PITCH_DEG: f32 = 20.172_33;
const CAMERA_ROLL_DEG: f32 = 0.350_36;
const CAMERA_FOCAL: f32 = 637.787_44;
const CAMERA_CENTER_X: f32 = 137.678_15;
const CAMERA_CENTER_Y: f32 = 158.317_33;
const CAMERA_DISTANCE: f32 = 49.773_2;

// Bedrock's cape bone hangs behind the torso (negative Z in preview space).
// The card pose adds a slight swing/twist over the 6-degree rest rotation.
const CAPE_PIVOT: [f32; 3] = [0.0, 8.0, -3.0];
const CAPE_OFFSET: [f32; 3] = [0.0, -8.0, 0.0];
const CAPE_ROTATION_DEG: [f32; 3] = [10.955_88, 1.141_73, 1.254_19];

#[derive(Clone, Copy)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct CuboidUv {
    top: Region,
    bottom: Region,
    right: Region,
    front: Region,
    left: Region,
    back: Region,
}

#[derive(Clone, Copy)]
struct Face {
    points: [[f32; 3]; 4],
    uvs: [[f32; 2]; 4],
}

#[derive(Clone)]
struct Frame {
    /// Source RGB bytes with alpha 255 when covered, otherwise 0.
    pixels: Vec<[u8; 4]>,
    depth: Vec<f32>,
}

impl Frame {
    fn new() -> Self {
        Self {
            pixels: vec![[0; 4]; RENDER_SIZE * RENDER_SIZE],
            depth: vec![f32::INFINITY; RENDER_SIZE * RENDER_SIZE],
        }
    }
}

struct Camera {
    eye: [f32; 3],
    right: [f32; 3],
    up: [f32; 3],
    forward: [f32; 3],
    focal: f32,
    center_x: f32,
    center_y: f32,
}

impl Camera {
    fn vanilla() -> Self {
        let resolution_scale = RENDER_SIZE as f32 / SIZE as f32;
        let yaw = CAMERA_YAW_DEG.to_radians();
        let pitch = CAMERA_PITCH_DEG.to_radians();
        let roll = CAMERA_ROLL_DEG.to_radians();
        let direction = [
            yaw.sin() * pitch.cos(),
            pitch.sin(),
            yaw.cos() * pitch.cos(),
        ];
        let eye = scale(direction, CAMERA_DISTANCE);
        let forward = scale(direction, -1.0);
        let right = normalize(cross(forward, [0.0, 1.0, 0.0]));
        let up = cross(right, forward);
        let (sin_roll, cos_roll) = roll.sin_cos();
        let rolled_right = add(scale(right, cos_roll), scale(up, sin_roll));
        let rolled_up = add(scale(right, -sin_roll), scale(up, cos_roll));
        Self {
            eye,
            right: rolled_right,
            up: rolled_up,
            forward,
            focal: CAMERA_FOCAL * resolution_scale,
            center_x: CAMERA_CENTER_X * resolution_scale,
            center_y: CAMERA_CENTER_Y * resolution_scale,
        }
    }

    fn project(&self, point: [f32; 3]) -> Option<([f32; 2], f32)> {
        let relative = sub(point, self.eye);
        let z = dot(relative, self.forward);
        if z <= 1e-4 {
            return None;
        }
        let x = dot(relative, self.right);
        let y = dot(relative, self.up);
        Some((
            [
                self.center_x + self.focal * x / z,
                self.center_y - self.focal * y / z,
            ],
            z,
        ))
    }
}

/// Cached vanilla-style thumbnail renderer. The dummy model is rasterized
/// once; rendering a cape clones the base frame and draws only the cape.
pub struct CapeThumbnailer {
    base: Frame,
    camera: Camera,
    cape_faces: Vec<Face>,
}

impl CapeThumbnailer {
    /// Build a renderer from the game's 64x64 vanilla `dummy.png` atlas.
    /// Rejects other dimensions because the vanilla UV layout is defined for
    /// the standard 64x64 skin atlas.
    pub fn new(dummy: RgbaImage) -> Result<Self, String> {
        if dummy.dimensions() != DUMMY_SIZE {
            return Err(format!(
                "vanilla dummy skin must be {}x{}, got {}x{}",
                DUMMY_SIZE.0,
                DUMMY_SIZE.1,
                dummy.width(),
                dummy.height()
            ));
        }
        let atlas = card_dummy_atlas(&dummy);
        let camera = Camera::vanilla();
        let mut base = Frame::new();
        for face in humanoid_faces() {
            rasterize(&mut base, &camera, &face, &atlas);
        }
        Ok(Self {
            base,
            camera,
            cape_faces: cape_faces(),
        })
    }

    /// Neutral fallback when the local game's `dummy.png` cannot be found.
    /// It keeps the same model, palette and framing without embedding game
    /// assets.
    pub fn neutral_fallback() -> Self {
        let dummy = RgbaImage::from_pixel(64, 64, Rgba([145, 145, 145, 255]));
        Self::new(dummy).expect("64x64 neutral dummy is valid")
    }

    /// Render one cape texture onto the dummy and encode a 256x256 RGBA PNG.
    pub fn render_png(&self, cape: &RgbaImage) -> Result<Vec<u8>, String> {
        let mut frame = self.base.clone();
        for face in &self.cape_faces {
            rasterize(&mut frame, &self.camera, face, cape);
        }
        let image = downsample(&frame);
        let mut output = Cursor::new(Vec::new());
        image
            .write_to(&mut output, ImageFormat::Png)
            .map_err(|e| format!("thumbnail encode failed: {e}"))?;
        Ok(output.into_inner())
    }
}

/// Load the game's vanilla dummy skin. BMCBL instances keep `data` beside
/// `Minecraft.Windows.exe`; redirected vanilla skin packs and a configured
/// skin-pack redirect are checked as well.
pub fn load_for_game(config: &Config, game_dir: &Path) -> Option<CapeThumbnailer> {
    for path in dummy_candidates(config, game_dir) {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(image) = image::load_from_memory_with_format(&bytes, ImageFormat::Png) else {
            continue;
        };
        let image = image.into_rgba8();
        if let Ok(renderer) = CapeThumbnailer::new(image) {
            return Some(renderer);
        }
    }
    None
}

fn dummy_candidates(config: &Config, game_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut push = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    let vanilla = |root: &Path| {
        root.join("data")
            .join("skin_packs")
            .join("vanilla")
            .join("dummy.png")
    };
    push(vanilla(game_dir));
    push(vanilla(&game_dir.join("Minecraft Bedrock")));
    if let Some(redirect) = config.vanilla_skin_pack_redirect.as_deref() {
        let redirect = Path::new(redirect.trim());
        if redirect.is_absolute() {
            if redirect.is_dir() {
                push(redirect.join("dummy.png"));
            } else {
                push(redirect.to_path_buf());
            }
        } else {
            let redirect = game_dir.join(redirect);
            if redirect.is_dir() {
                push(redirect.join("dummy.png"));
            } else {
                push(redirect);
            }
        }
    }
    let redirection_root = config.redirection_root.trim();
    if !redirection_root.is_empty() {
        let root = Path::new(redirection_root);
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            game_dir.join(root)
        };
        push(vanilla(&root));
    }
    candidates
}

/// Normalizes the local dummy atlas into the DressingRoom card palette while
/// keeping the local texture's face coverage. Each face gets a 1-texel light
/// border and a flat interior; side faces use the darker studio shade.
fn card_dummy_atlas(source: &RgbaImage) -> RgbaImage {
    let mut atlas = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(0, 0, 8, 8, 8),
        &head_palette(),
    );
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(16, 16, 8, 12, 4),
        &body_palette(),
    );
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(40, 16, 4, 12, 4),
        &body_palette(),
    );
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(32, 48, 4, 12, 4),
        &body_palette(),
    );
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(0, 16, 4, 12, 4),
        &leg_palette(),
    );
    fill_part(
        &mut atlas,
        source,
        cuboid_uv(16, 48, 4, 12, 4),
        &leg_palette(),
    );
    atlas
}

struct Palette {
    bright: ([u8; 3], [u8; 3]),
    dark: ([u8; 3], [u8; 3]),
    top: ([u8; 3], [u8; 3]),
    bottom: ([u8; 3], [u8; 3]),
}

fn head_palette() -> Palette {
    Palette {
        bright: ([129, 129, 129], [145, 145, 145]),
        dark: ([113, 113, 113], [127, 127, 127]),
        top: ([126, 126, 126], [141, 141, 141]),
        bottom: ([64, 64, 64], [72, 72, 72]),
    }
}

fn body_palette() -> Palette {
    Palette {
        bright: ([128, 130, 128], [144, 146, 144]),
        dark: ([112, 114, 112], [126, 128, 126]),
        top: ([125, 127, 125], [140, 142, 140]),
        bottom: ([64, 65, 64], [72, 73, 72]),
    }
}

fn leg_palette() -> Palette {
    Palette {
        bright: ([56, 55, 56], [64, 63, 64]),
        dark: ([51, 50, 51], [60, 59, 60]),
        top: ([50, 49, 50], [57, 56, 57]),
        bottom: ([28, 28, 28], [32, 31, 32]),
    }
}

fn fill_part(atlas: &mut RgbaImage, source: &RgbaImage, uv: CuboidUv, palette: &Palette) {
    fill_region(atlas, source, uv.top, palette.top);
    fill_region(atlas, source, uv.bottom, palette.bottom);
    fill_region(atlas, source, uv.right, palette.dark);
    fill_region(atlas, source, uv.front, palette.bright);
    fill_region(atlas, source, uv.left, palette.dark);
    fill_region(atlas, source, uv.back, palette.bright);
}

fn fill_region(
    atlas: &mut RgbaImage,
    source: &RgbaImage,
    region: Region,
    palette: ([u8; 3], [u8; 3]),
) {
    let (inner, border) = palette;
    for y in 0..region.height {
        for x in 0..region.width {
            let atlas_x = region.x + x;
            let atlas_y = region.y + y;
            let alpha = source.get_pixel(atlas_x, atlas_y)[3] as f32 / 255.0;
            if alpha <= ALPHA_CUTOFF {
                continue;
            }
            let edge = x == 0 || y == 0 || x + 1 == region.width || y + 1 == region.height;
            let color = if edge { border } else { inner };
            atlas.put_pixel(atlas_x, atlas_y, Rgba([color[0], color[1], color[2], 255]));
        }
    }
}

fn cuboid_uv(x: u32, y: u32, width: u32, height: u32, depth: u32) -> CuboidUv {
    CuboidUv {
        top: Region {
            x: x + depth,
            y,
            width,
            height: depth,
        },
        bottom: Region {
            x: x + depth + width,
            y,
            width,
            height: depth,
        },
        right: Region {
            x,
            y: y + depth,
            width: depth,
            height,
        },
        front: Region {
            x: x + depth,
            y: y + depth,
            width,
            height,
        },
        left: Region {
            x: x + depth + width,
            y: y + depth,
            width: depth,
            height,
        },
        back: Region {
            x: x + depth * 2 + width,
            y: y + depth,
            width,
            height,
        },
    }
}

fn humanoid_faces() -> Vec<Face> {
    let mut faces = Vec::new();
    let parts = [
        ([0.0, 12.0, 0.0], [8.0, 8.0, 8.0], cuboid_uv(0, 0, 8, 8, 8)),
        (
            [0.0, 2.0, 0.0],
            [8.0, 12.0, 4.0],
            cuboid_uv(16, 16, 8, 12, 4),
        ),
        (
            [6.0, 2.0, 0.0],
            [4.0, 12.0, 4.0],
            cuboid_uv(32, 48, 4, 12, 4),
        ),
        (
            [-6.0, 2.0, 0.0],
            [4.0, 12.0, 4.0],
            cuboid_uv(40, 16, 4, 12, 4),
        ),
        (
            [2.0, -10.0, 0.0],
            [4.0, 12.0, 4.0],
            cuboid_uv(16, 48, 4, 12, 4),
        ),
        (
            [-2.0, -10.0, 0.0],
            [4.0, 12.0, 4.0],
            cuboid_uv(0, 16, 4, 12, 4),
        ),
    ];
    for (center, size, uv) in parts {
        faces.extend(cuboid_faces(size, &uv, DUMMY_ATLAS, |point| {
            add(point, center)
        }));
    }
    faces
}

fn cape_faces() -> Vec<Face> {
    let mut uv = cuboid_uv(0, 0, 10, 16, 1);
    std::mem::swap(&mut uv.front, &mut uv.back);
    let rotation = [
        CAPE_ROTATION_DEG[0].to_radians(),
        CAPE_ROTATION_DEG[1].to_radians(),
        CAPE_ROTATION_DEG[2].to_radians(),
    ];
    cuboid_faces([10.0, 16.0, 1.0], &uv, CAPE_ATLAS, |point| {
        let local = add(point, CAPE_OFFSET);
        let rotated = rotate_euler(local, rotation);
        add(rotated, CAPE_PIVOT)
    })
}

fn cuboid_faces(
    size: [f32; 3],
    uv: &CuboidUv,
    atlas: (f32, f32),
    transform: impl Fn([f32; 3]) -> [f32; 3],
) -> Vec<Face> {
    let regions = [
        (FaceKind::Top, uv.top),
        (FaceKind::Bottom, uv.bottom),
        (FaceKind::Right, uv.right),
        (FaceKind::Front, uv.front),
        (FaceKind::Left, uv.left),
        (FaceKind::Back, uv.back),
    ];
    let mut faces = Vec::with_capacity(6);
    for (face, region) in regions {
        let corners = face_corners(size, face);
        let points = corners.map(&transform);
        faces.push(Face {
            points,
            uvs: face_uvs(region, atlas),
        });
    }
    faces
}

#[derive(Clone, Copy)]
enum FaceKind {
    Top,
    Bottom,
    Right,
    Front,
    Left,
    Back,
}

/// Corners matching the launcher cuboid builder: `front` faces +Z, `back` -Z,
/// `right` -X, `left` +X, `top` +Y, `bottom` -Y.
fn face_corners(size: [f32; 3], face: FaceKind) -> [[f32; 3]; 4] {
    let w = size[0] * 0.5;
    let h = size[1] * 0.5;
    let d = size[2] * 0.5;
    match face {
        FaceKind::Front => [[-w, -h, d], [w, -h, d], [w, h, d], [-w, h, d]],
        FaceKind::Back => [[w, -h, -d], [-w, -h, -d], [-w, h, -d], [w, h, -d]],
        FaceKind::Right => [[-w, -h, -d], [-w, -h, d], [-w, h, d], [-w, h, -d]],
        FaceKind::Left => [[w, -h, d], [w, -h, -d], [w, h, -d], [w, h, d]],
        FaceKind::Top => [[-w, h, d], [w, h, d], [w, h, -d], [-w, h, -d]],
        FaceKind::Bottom => [[w, -h, -d], [-w, -h, -d], [-w, -h, d], [w, -h, d]],
    }
}

fn face_uvs(region: Region, atlas: (f32, f32)) -> [[f32; 2]; 4] {
    let left = region.x as f32 / atlas.0;
    let right = (region.x + region.width) as f32 / atlas.0;
    let top = region.y as f32 / atlas.1;
    let bottom = (region.y + region.height) as f32 / atlas.1;
    [[left, bottom], [right, bottom], [right, top], [left, top]]
}

fn rotate_euler(point: [f32; 3], rotation: [f32; 3]) -> [f32; 3] {
    let point = rotate_x(point, rotation[0]);
    let point = rotate_y(point, rotation[1]);
    rotate_z(point, rotation[2])
}

fn rotate_x(point: [f32; 3], angle: f32) -> [f32; 3] {
    let (sin, cos) = angle.sin_cos();
    [
        point[0],
        point[1] * cos - point[2] * sin,
        point[1] * sin + point[2] * cos,
    ]
}

fn rotate_y(point: [f32; 3], angle: f32) -> [f32; 3] {
    let (sin, cos) = angle.sin_cos();
    [
        point[0] * cos + point[2] * sin,
        point[1],
        -point[0] * sin + point[2] * cos,
    ]
}

fn rotate_z(point: [f32; 3], angle: f32) -> [f32; 3] {
    let (sin, cos) = angle.sin_cos();
    [
        point[0] * cos - point[1] * sin,
        point[0] * sin + point[1] * cos,
        point[2],
    ]
}

fn rasterize(frame: &mut Frame, camera: &Camera, face: &Face, texture: &RgbaImage) {
    let mut projected = [None; 4];
    for (index, point) in face.points.iter().enumerate() {
        projected[index] = camera.project(*point);
    }
    if projected.iter().any(Option::is_none) {
        return;
    }
    let mut uv_min = [f32::INFINITY; 2];
    let mut uv_max = [f32::NEG_INFINITY; 2];
    for uv in face.uvs {
        for axis in 0..2 {
            uv_min[axis] = uv_min[axis].min(uv[axis]);
            uv_max[axis] = uv_max[axis].max(uv[axis]);
        }
    }
    let tex_width = texture.width() as f32;
    let tex_height = texture.height() as f32;
    for triangle in [[0usize, 1, 2], [0, 2, 3]] {
        let (Some((a_screen, a_z)), Some((b_screen, b_z)), Some((c_screen, c_z))) = (
            projected[triangle[0]],
            projected[triangle[1]],
            projected[triangle[2]],
        ) else {
            continue;
        };
        let min_x = a_screen[0]
            .min(b_screen[0])
            .min(c_screen[0])
            .floor()
            .max(0.0) as i32;
        let max_x = a_screen[0]
            .max(b_screen[0])
            .max(c_screen[0])
            .ceil()
            .min((RENDER_SIZE - 1) as f32) as i32;
        let min_y = a_screen[1]
            .min(b_screen[1])
            .min(c_screen[1])
            .floor()
            .max(0.0) as i32;
        let max_y = a_screen[1]
            .max(b_screen[1])
            .max(c_screen[1])
            .ceil()
            .min((RENDER_SIZE - 1) as f32) as i32;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let determinant = (b_screen[0] - a_screen[0]) * (c_screen[1] - a_screen[1])
            - (b_screen[1] - a_screen[1]) * (c_screen[0] - a_screen[0]);
        if determinant.abs() < 1e-9 {
            continue;
        }
        let a_uv = face.uvs[triangle[0]];
        let b_uv = face.uvs[triangle[1]];
        let c_uv = face.uvs[triangle[2]];
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let sample_x = x as f32 + 0.5;
                let sample_y = y as f32 + 0.5;
                let w0 = ((b_screen[0] - sample_x) * (c_screen[1] - sample_y)
                    - (b_screen[1] - sample_y) * (c_screen[0] - sample_x))
                    / determinant;
                let w1 = ((c_screen[0] - sample_x) * (a_screen[1] - sample_y)
                    - (c_screen[1] - sample_y) * (a_screen[0] - sample_x))
                    / determinant;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let inv_z = w0 / a_z + w1 / b_z + w2 / c_z;
                if inv_z <= 0.0 {
                    continue;
                }
                let z = 1.0 / inv_z;
                let index = y as usize * RENDER_SIZE + x as usize;
                if z >= frame.depth[index] {
                    continue;
                }
                // Keep sampling inside the face's atlas island; exact bounds
                // would floor into the neighbouring face region.
                let u = ((w0 * a_uv[0] / a_z + w1 * b_uv[0] / b_z + w2 * c_uv[0] / c_z) * z)
                    .clamp(uv_min[0], (uv_max[0] - 1e-5).max(uv_min[0]));
                let v = ((w0 * a_uv[1] / a_z + w1 * b_uv[1] / b_z + w2 * c_uv[1] / c_z) * z)
                    .clamp(uv_min[1], (uv_max[1] - 1e-5).max(uv_min[1]));
                let tex_x = ((u * tex_width).floor() as i32).clamp(0, texture.width() as i32 - 1);
                let tex_y = ((v * tex_height).floor() as i32).clamp(0, texture.height() as i32 - 1);
                let source = texture.get_pixel(tex_x as u32, tex_y as u32);
                if source[3] as f32 / 255.0 <= ALPHA_CUTOFF {
                    continue;
                }
                frame.pixels[index] = [source[0], source[1], source[2], 255];
                frame.depth[index] = z;
            }
        }
    }
}

fn downsample(frame: &Frame) -> RgbaImage {
    let mut image = RgbaImage::new(SIZE as u32, SIZE as u32);
    let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut total = [0.0f32; 3];
            let mut covered = 0u32;
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let index = (y * SUPERSAMPLE + sy) * RENDER_SIZE + (x * SUPERSAMPLE + sx);
                    let pixel = frame.pixels[index];
                    if pixel[3] > 0 {
                        total[0] += pixel[0] as f32 / 255.0;
                        total[1] += pixel[1] as f32 / 255.0;
                        total[2] += pixel[2] as f32 / 255.0;
                        covered += 1;
                    }
                }
            }
            if covered == 0 {
                continue;
            }
            let inverse = 1.0 / covered as f32;
            let alpha = ((covered as f32 / samples) * 255.0 + 0.5) as u8;
            image.put_pixel(
                x as u32,
                y as u32,
                Rgba([
                    (total[0] * inverse * 255.0 + 0.5) as u8,
                    (total[1] * inverse * 255.0 + 0.5) as u8,
                    (total[2] * inverse * 255.0 + 0.5) as u8,
                    alpha,
                ]),
            );
        }
    }
    image
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], factor: f32) -> [f32; 3] {
    [a[0] * factor, a[1] * factor, a[2] * factor]
}

fn normalize(a: [f32; 3]) -> [f32; 3] {
    let length = dot(a, a).sqrt();
    if length <= 1e-6 {
        [0.0, 1.0, 0.0]
    } else {
        scale(a, 1.0 / length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_dummy(color: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(64, 64, Rgba(color))
    }

    fn split_cape(scale: u32) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(64 * scale, 32 * scale, Rgba([20, 30, 40, 255]));
        for y in scale..17 * scale {
            for x in scale..11 * scale {
                image.put_pixel(x, y, Rgba([220, 30, 40, 255]));
            }
            for x in 12 * scale..22 * scale {
                image.put_pixel(x, y, Rgba([0, 255, 0, 255]));
            }
        }
        image
    }

    fn count_color(image: &RgbaImage, color: [u8; 3]) -> usize {
        image
            .pixels()
            .filter(|pixel| pixel.0[3] == 255 && pixel.0[..3] == color)
            .count()
    }

    fn count_card_dummy_pixels(image: &RgbaImage) -> usize {
        let palette = [
            [129, 129, 129],
            [145, 145, 145],
            [113, 113, 113],
            [127, 127, 127],
            [128, 130, 128],
            [144, 146, 144],
            [112, 114, 112],
            [126, 128, 126],
            [56, 55, 56],
            [64, 63, 64],
        ];
        image
            .pixels()
            .filter(|pixel| {
                pixel.0[3] == 255 && palette.contains(&[pixel.0[0], pixel.0[1], pixel.0[2]])
            })
            .count()
    }

    #[test]
    fn vanilla_style_render_uses_outer_back_and_card_dummy() {
        let renderer = CapeThumbnailer::new(solid_dummy([120, 120, 120, 255])).unwrap();
        let bytes = renderer.render_png(&split_cape(1)).unwrap();
        let preview = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(preview.dimensions(), (256, 256));
        assert_eq!(preview.get_pixel(0, 0), &Rgba([0, 0, 0, 0]));
        assert_eq!(preview.get_pixel(128, 128), &Rgba([220, 30, 40, 255]));
        assert_eq!(preview.get_pixel(124, 132), &Rgba([220, 30, 40, 255]));
        let red = count_color(&preview, [220, 30, 40]);
        let green = count_color(&preview, [0, 255, 0]);
        assert!(
            red > 5_000,
            "outer cape back must cover the lower-right area"
        );
        assert_eq!(
            green, 0,
            "cape lining must stay hidden behind the back face"
        );
        let dummy = count_card_dummy_pixels(&preview);
        assert!(
            dummy > 5_000,
            "card dummy must remain visible around the cape"
        );
    }

    #[test]
    fn compact_frame_box_filter_keeps_float_rounding_and_transparent_black() {
        let mut frame = Frame::new();
        let mut seed = 71u32;
        for pixel in &mut frame.pixels {
            *pixel = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            });
            pixel[3] = if pixel[3] < 128 { 0 } else { 255 };
        }
        let expected = RgbaImage::from_fn(SIZE as u32, SIZE as u32, |x, y| {
            let mut total = [0.0f32; 3];
            let mut covered = 0u32;
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let pixel = frame.pixels[(y as usize * SUPERSAMPLE + sy) * RENDER_SIZE
                        + x as usize * SUPERSAMPLE + sx];
                    let rgba = pixel.map(|v| v as f32 / 255.0);
                    if rgba[3] > 0.0 {
                        for c in 0..3 {
                            total[c] += rgba[c];
                        }
                        covered += 1;
                    }
                }
            }
            if covered == 0 {
                return Rgba([0; 4]);
            }
            let inv = 1.0 / covered as f32;
            Rgba([
                (total[0] * inv * 255.0 + 0.5) as u8,
                (total[1] * inv * 255.0 + 0.5) as u8,
                (total[2] * inv * 255.0 + 0.5) as u8,
                ((covered as f32 / (SUPERSAMPLE * SUPERSAMPLE) as f32) * 255.0 + 0.5) as u8,
            ])
        });
        assert_eq!(downsample(&frame), expected);
        assert_eq!(frame.pixels.len() * size_of::<[u8; 4]>(), 1024 * 1024);
        assert_eq!(frame.depth.len() * size_of::<f32>(), 1024 * 1024);
    }

    #[test]
    fn compact_frame_preserves_cape_alpha_cutoff() {
        let renderer = CapeThumbnailer::new(solid_dummy([0, 0, 0, 0])).unwrap();
        let render = |alpha| {
            let cape = RgbaImage::from_pixel(64, 32, Rgba([220, 30, 40, alpha]));
            image::load_from_memory(&renderer.render_png(&cape).unwrap())
                .unwrap().into_rgba8()
        };
        assert!(render(10).pixels().all(|p| p.0 == [0; 4]));
        assert!(render(11).pixels().any(|p| p.0[3] > 0));
    }

    #[test]
    fn high_resolution_cape_uses_the_same_atlas_uvs() {
        let renderer = CapeThumbnailer::new(solid_dummy([120, 120, 120, 255])).unwrap();
        let bytes = renderer.render_png(&split_cape(2)).unwrap();
        let preview = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(preview.get_pixel(180, 170), &Rgba([220, 30, 40, 255]));
        assert!(count_color(&preview, [220, 30, 40]) > 5_000);
    }

    #[test]
    fn local_game_dummy_is_preferred_over_fallback() {
        let root = std::env::temp_dir().join(format!(
            "bloader-vanilla-dummy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let folder = root.join("data").join("skin_packs").join("vanilla");
        std::fs::create_dir_all(&folder).unwrap();
        // A fully transparent local dummy removes the mannequin coverage; the
        // fallback still renders the card dummy, proving the local atlas won.
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(solid_dummy([0, 0, 0, 0]))
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        std::fs::write(folder.join("dummy.png"), bytes.get_ref()).unwrap();
        let renderer = load_for_game(&Config::default(), &root).expect("local dummy found");
        let local = image::load_from_memory(&renderer.render_png(&split_cape(1)).unwrap())
            .unwrap()
            .into_rgba8();
        assert_eq!(
            count_card_dummy_pixels(&local),
            0,
            "local dummy.png coverage must replace the fallback mannequin"
        );
        assert!(count_color(&local, [220, 30, 40]) > 5_000);
        let fallback = CapeThumbnailer::neutral_fallback()
            .render_png(&split_cape(1))
            .unwrap();
        let fallback = image::load_from_memory(&fallback).unwrap().into_rgba8();
        assert!(
            count_card_dummy_pixels(&fallback) > 5_000,
            "neutral fallback must keep the card dummy"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_local_dummy_returns_none() {
        let root = std::env::temp_dir().join(format!(
            "bloader-missing-dummy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(load_for_game(&Config::default(), &root).is_none());
    }
}
