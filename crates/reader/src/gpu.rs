//! GPU resources and the egui paint callbacks that draw the reading stage.
//!
//! As in photocraft's `gpu_canvas`, resources live in egui-wgpu's
//! `callback_resources` and each frame's callbacks carry only plain view
//! data. A frame of the stage is two callbacks, with egui's own shapes
//! (page shadows) between them:
//!
//! 1. [`BackdropCallback`]: a background effect fills the whole stage, the
//!    window below the top bar, so it runs on behind floating panels.
//! 2. A [`ViewCallback`] per pane: `prepare` draws paper and resident pages
//!    with `pdf-gpu` into the tab's own single-sampled [`OffscreenTarget`]
//!    (egui's own pass has no MSAA or stencil), then a content effect
//!    composites the page image over the backdrop: the plain "present"
//!    effect, or a transition from a snapshot of the previous view (another
//!    tab's last image, or the page before a turn) to the new image.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Instant,
};

use eframe::egui_wgpu::{self, CallbackResources, CallbackTrait, ScreenDescriptor};
use glyphst_effects::{EffectInputs, EffectRegistry, PRESENT, PreparedEffect, SOLID};
use glyphst_pdf::vector::{LayerImage, PageRect};
use glyphst_pdf_gpu::{
    Camera, DrawOptions, DrawStats, GpuPage, LayerUpload, OffscreenTarget, OverviewJob, PageUpload,
    PreparedPage, Renderer, SAMPLE_COUNT, STENCIL_FORMAT, STENCIL_REVEAL_BIT,
};
use wgpu::util::DeviceExt as _;

/// GPU memory kept for resident pages; least recently drawn pages beyond it
/// are dropped (visible pages never are).
pub const PAGE_BUDGET_BYTES: u64 = 1 << 30;
const OVERVIEW_DIMENSION: u32 = 8192;
/// Bytes of page geometry and images written to the GPU per frame, so a
/// dense page loads over a few frames instead of in one long one.
pub const UPLOAD_BYTES_PER_FRAME: u64 = 4 << 20;

/// A page of a document tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageKey {
    pub tab: u64,
    pub page: usize,
}

/// One visible page of a view.
#[derive(Clone, Copy, Debug)]
pub struct PageDraw {
    pub page: usize,
    pub camera: Camera,
    /// Paper rectangle in view pixels: `[x0, y0, x1, y1]`.
    pub paper: [f32; 4],
}

/// An effect and its parameter values.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectUse {
    pub id: String,
    pub params: [f32; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransitionUse {
    pub effect: EffectUse,
    pub progress: f32,
    pub direction: f32,
    /// Where the switch came from, in view pixels.
    pub origin: Option<[f32; 2]>,
    pub seed: f32,
    /// Played back: the view drawn is the outgoing image and the snapshot
    /// the incoming one.
    pub reversed: bool,
    /// On a transition's first frame, what becomes the outgoing view;
    /// later frames keep that snapshot.
    pub capture: Option<Capture>,
}

/// A transition's outgoing image, made into the view's snapshot.
#[derive(Clone, Debug, PartialEq)]
pub enum Capture {
    /// The last image of a tab's view, or of a tab just closed.
    View(u64),
    /// What a transition running in `tab`'s view shows, drawn once more.
    Composite {
        tab: u64,
        effect: EffectUse,
        progress: f32,
        direction: f32,
        origin: Option<[f32; 2]>,
        seed: f32,
        reversed: bool,
    },
    /// Nothing: the view comes in over the background.
    Clear,
}

/// Physical pixel size egui uses for a callback in `rect`.
pub fn pixel_size(rect: egui::Rect, pixels_per_point: f32) -> [u32; 2] {
    let size = |min: f32, max: f32| {
        ((max * pixels_per_point).round() - (min * pixels_per_point).round()).max(1.0) as u32
    };
    [size(rect.min.x, rect.max.x), size(rect.min.y, rect.max.y)]
}

/// The size of a view's target for a pane of `size` pixels in a window of
/// `window` pixels: the window's, so a pane that changes size (a panel
/// sliding, a split being dragged) draws into the same image; the pane
/// shows its top-left part (effects read it as `EffectInputs::extent`).
pub fn target_size(size: [u32; 2], window: [u32; 2]) -> [u32; 2] {
    [size[0].max(window[0]), size[1].max(window[1])]
}

#[derive(Clone, Debug, Default)]
pub struct FrameStats {
    pub encode_ms: f64,
    pub draw: DrawStats,
    pub resident: usize,
    pub gpu_bytes: u64,
}

struct Resident {
    page: GpuPage,
    /// The version of its source it was drawn from.
    version: u64,
    last_drawn: u64,
}

/// A page's blocks revealing its new version (see `reveal`), in page
/// points. Unresolved characters are masked: the page's base (its drawing
/// without the translation) shows there instead of the new drawing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageReveal {
    pub page: usize,
    /// Areas marked with the reveal bit, then the resolved cells inside
    /// them cleared again.
    pub mask: Vec<PageRect>,
    pub unmask: Vec<PageRect>,
    /// Blocks not started (also masked): the replaced drawing at full
    /// strength over their originals…
    pub hold: Vec<PageRect>,
    /// …and fading over these at these opacities…
    pub fade_out: Vec<(PageRect, f32)>,
    /// …and the new drawing over the masked parts of these.
    pub fade_in: Vec<(PageRect, f32)>,
}

impl PageReveal {
    pub fn is_empty(&self) -> bool {
        self.mask.is_empty()
            && self.hold.is_empty()
            && self.fade_out.is_empty()
            && self.fade_in.is_empty()
    }
}

/// Something being written to the GPU a chunk per frame: a page (with its
/// first raster layers), or a raster layer re-rasterized for the view.
enum Upload {
    Page {
        key: PageKey,
        version: u64,
        upload: Box<PageUpload<Box<PreparedPage>>>,
        /// Milliseconds spent on it so far.
        ms: f64,
        begun: Instant,
        /// Milliseconds from its start until it could first be drawn.
        visible_ms: Option<f64>,
    },
    Layer {
        key: PageKey,
        upload: LayerUpload,
    },
    /// A part of a page's preview, drawn until the page itself is.
    Part {
        key: PageKey,
        upload: Box<PageUpload<Box<PreparedPage>>>,
    },
    /// A page's base, for a reveal.
    Base {
        key: PageKey,
        version: u64,
        upload: Box<PageUpload<Box<PreparedPage>>>,
    },
}

/// How long a page upload took, in milliseconds.
pub struct UploadTimes {
    /// Time spent writing it, across frames.
    pub cpu_ms: f64,
    /// From its start until it could first be drawn (coarse).
    pub visible_ms: f64,
    /// From its start until every level was written.
    pub complete_ms: f64,
}

/// The page `key` being uploaded, once it can be drawn.
fn partial_page(uploads: &VecDeque<Upload>, key: PageKey) -> Option<&GpuPage> {
    uploads.iter().find_map(|upload| match upload {
        Upload::Page { key: k, upload, .. } if *k == key => upload.page(),
        _ => None,
    })
}

impl Upload {
    fn key(&self) -> PageKey {
        match self {
            Self::Page { key, .. }
            | Self::Layer { key, .. }
            | Self::Part { key, .. }
            | Self::Base { key, .. } => *key,
        }
    }
}

/// A tab's view: the target its pages are drawn into, the outgoing image
/// of a transition, and this frame's prepared effects.
struct ViewState {
    target: OffscreenTarget,
    snapshot: Option<Snapshot>,
    /// The pages with the view's overlay (page tint) applied.
    tinted: Option<Snapshot>,
    /// Whether the last frame's image is `tinted` rather than `target`.
    shows_tinted: bool,
    prepared: Vec<PreparedEffect>,
    last_drawn: u64,
    /// The part of the target the pane showed last, in pixels.
    shown: [u32; 2],
}

impl ViewState {
    /// The view's last finished image.
    fn image(&self) -> &wgpu::Texture {
        match (&self.tinted, self.shows_tinted) {
            (Some(tinted), true) => &tinted.texture,
            _ => self.target.texture(),
        }
    }

    /// [`Self::image`] to sample.
    fn image_view(&self) -> &wgpu::TextureView {
        match (&self.tinted, self.shows_tinted) {
            (Some(tinted), true) => &tinted.view,
            _ => self.target.view(),
        }
    }
}

/// Frames a view is kept after it was last drawn, for a transition from it.
const VIEW_KEEP_FRAMES: u64 = 240;
/// Frames a closed tab's last image is kept, for the transition its close
/// starts.
const ORPHAN_KEEP_FRAMES: u64 = 8;

struct Snapshot {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: [u32; 2],
}

pub struct ReaderGpu {
    renderer: Renderer,
    format: wgpu::TextureFormat,
    effects: EffectRegistry,
    pages: HashMap<PageKey, Resident>,
    /// Pages whose drawing, once replaced, is kept for a reveal…
    keep_replaced: HashSet<PageKey>,
    /// …and the drawings kept, until the reveal ends.
    retired: HashMap<PageKey, GpuPage>,
    /// Revealing pages' bases (their drawing without the translation) and
    /// the version each is the base of.
    bases: HashMap<PageKey, (u64, GpuPage)>,
    /// Preview parts of pages still loading, drawn in order until the page
    /// itself is written.
    parts: HashMap<PageKey, Vec<GpuPage>>,
    /// Overviews being built, one tile per frame (see `step_overview`).
    overviews: HashMap<PageKey, OverviewJob>,
    /// Uploads in order; the first is written a chunk per frame.
    uploads: VecDeque<Upload>,
    /// Staging memory for uploads, reused from frame to frame.
    belt: wgpu::util::StagingBelt,
    frame: u64,
    /// Each shown tab's view, by tab id.
    views: HashMap<u64, ViewState>,
    /// The book switcher's card of each tab: its view, smaller.
    cards: HashMap<u64, Snapshot>,
    /// The last images of tabs just closed, with the frame they closed on.
    orphans: HashMap<u64, (wgpu::Texture, u64)>,
    paper: wgpu::RenderPipeline,
    paper_bind_group: wgpu::BindGroup,
    paper_color: wgpu::Buffer,
    /// A 1×1 texture for the backdrop's effect inputs; backgrounds don't
    /// sample them.
    blank: wgpu::TextureView,
    /// The wallpaper image, mipmapped, for backgrounds that draw it.
    wallpaper: Option<wgpu::TextureView>,
    /// Two sample pages that previews of transitions and tints show.
    samples: [wgpu::TextureView; 2],
    /// This frame's previews, by card.
    previews: HashMap<String, PreparedEffect>,
    backdrop: Option<PreparedEffect>,
    /// While a switch sweeps the backdrop: the two backgrounds' images.
    sweep: Option<[Snapshot; 2]>,
    pub stats: FrameStats,
    /// View targets made so far (the benchmark counts them).
    pub targets_made: u64,
}

impl ReaderGpu {
    pub fn install(render_state: &egui_wgpu::RenderState, user_effects: Option<&std::path::Path>) {
        let device = &render_state.device;
        let format = render_state.target_format;
        let module = device.create_shader_module(wgpu::include_wgsl!("paper.wgsl"));
        let paper_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("paper"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let paper_color = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("paper"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let paper_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("paper"),
            layout: &paper_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: paper_color.as_entire_binding(),
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("paper"),
            bind_group_layouts: &[Some(&paper_layout)],
            immediate_size: 0,
        });
        let paper = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("paper"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_paper"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 8,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2],
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_paper"),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            // Page passes carry a stencil attachment; paper ignores it.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: STENCIL_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: SAMPLE_COUNT,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        });
        let mut effects = EffectRegistry::new(device, format);
        if let Some(dir) = user_effects {
            effects.reload_user(device, dir);
        }
        let blank = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("backdrop_input"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let gpu = Self {
            renderer: Renderer::new(device, format),
            format,
            effects,
            pages: HashMap::new(),
            keep_replaced: HashSet::new(),
            retired: HashMap::new(),
            bases: HashMap::new(),
            parts: HashMap::new(),
            overviews: HashMap::new(),
            uploads: VecDeque::new(),
            belt: wgpu::util::StagingBelt::new(device.clone(), UPLOAD_BYTES_PER_FRAME),
            frame: 0,
            views: HashMap::new(),
            orphans: HashMap::new(),
            cards: HashMap::new(),
            paper,
            paper_bind_group,
            paper_color,
            blank,
            wallpaper: None,
            samples: [0, 1].map(|index| sample_page(device, &render_state.queue, index)),
            previews: HashMap::new(),
            backdrop: None,
            sweep: None,
            stats: FrameStats::default(),
            targets_made: 0,
        };
        render_state.renderer.write().callback_resources.insert(gpu);
    }

    pub fn effects(&self) -> &EffectRegistry {
        &self.effects
    }

    /// Loads the user's effects again from `dir`.
    pub fn reload_effects(&mut self, device: &wgpu::Device, dir: &std::path::Path) {
        self.effects.reload_user(device, dir);
    }

    /// Uses `image` (or none) as the wallpaper. Written at once: this
    /// happens when the user picks one, not while reading.
    pub fn set_wallpaper(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: Option<&crate::wallpaper::WallpaperImage>,
    ) {
        self.wallpaper = image.map(|image| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("wallpaper"),
                size: wgpu::Extent3d {
                    width: image.size[0],
                    height: image.size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: image.mips.len() as u32 + 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let levels = std::iter::once((image.rgba.as_slice(), image.size)).chain(
                image
                    .mips
                    .iter()
                    .map(|(pixels, size)| (pixels.as_slice(), *size)),
            );
            for (mip, (pixels, [width, height])) in levels.enumerate() {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: mip as u32,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width * 4),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
            texture.create_view(&Default::default())
        });
    }

    /// The source version `key` is drawn from, once wholly on the GPU.
    pub fn resident_version(&self, key: PageKey) -> Option<u64> {
        self.pages.get(&key).map(|resident| resident.version)
    }

    /// Keeps `key`'s drawing when the next version replaces it, for a
    /// reveal (see [`RevealClip`]).
    pub fn keep_replaced(&mut self, key: PageKey) {
        self.keep_replaced.insert(key);
    }

    /// Lets `key`'s replaced drawing and base go once its reveal is over.
    pub fn release_retired(&mut self, key: PageKey) {
        self.retired.remove(&key);
        self.bases.remove(&key);
        self.keep_replaced.remove(&key);
    }

    /// The version `key`'s base is drawn for, once wholly on the GPU.
    pub fn base_version(&self, key: PageKey) -> Option<u64> {
        self.bases.get(&key).map(|(version, _)| *version)
    }

    /// Whether `key` and its base clip shallowly enough to be masked.
    pub fn maskable(&self, key: PageKey) -> bool {
        let shallow = |page: &GpuPage| page.max_clip_depth() < STENCIL_REVEAL_BIT - 1;
        self.pages
            .get(&key)
            .is_some_and(|resident| shallow(&resident.page))
            && self.bases.get(&key).is_none_or(|(_, base)| shallow(base))
    }

    /// Starts writing `key`'s base for `version` (see [`PageReveal`]).
    pub fn begin_base(
        &mut self,
        device: &wgpu::Device,
        key: PageKey,
        version: u64,
        prepared: Box<PreparedPage>,
        layers: Vec<(usize, LayerImage)>,
    ) {
        let mut upload = self.renderer.begin_upload(device, prepared);
        for (index, image) in layers {
            upload.add_layer(
                self.renderer
                    .begin_layer(device, index, image.rect, image.rgba, image.size),
            );
        }
        self.uploads.push_back(Upload::Base {
            key,
            version,
            upload: Box::new(upload),
        });
    }

    /// Whether `key` is on the GPU or being written to it.
    pub fn is_resident(&self, key: PageKey) -> bool {
        self.pages.contains_key(&key)
            || self
                .uploads
                .iter()
                .any(|upload| matches!(upload, Upload::Page { key: k, .. } if *k == key))
    }

    /// A thumbnail of `key` drawn from its vectors (see
    /// [`Renderer::render_thumbnail`]), once it is wholly on the GPU.
    pub fn render_thumbnail(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: PageKey,
        scale: f32,
        max_side: u32,
    ) -> Option<wgpu::Texture> {
        let resident = self.pages.get(&key)?;
        Some(
            self.renderer
                .render_thumbnail(device, queue, &resident.page, scale, max_side),
        )
    }

    /// Whether `key` can be drawn: it is resident, or enough of it is
    /// written to draw a coarse version.
    pub fn is_drawable(&self, key: PageKey) -> bool {
        self.pages.contains_key(&key)
            || partial_page(&self.uploads, key).is_some()
            || self.parts.get(&key).is_some_and(|parts| !parts.is_empty())
    }

    /// Whether `key` is drawn from its preview's parts, the page itself
    /// not being drawable yet.
    pub fn is_previewing(&self, key: PageKey) -> bool {
        !self.pages.contains_key(&key)
            && partial_page(&self.uploads, key).is_none()
            && self.parts.get(&key).is_some_and(|parts| !parts.is_empty())
    }

    /// Whether `key` is wholly on the GPU, with no newer version of it
    /// being written.
    pub fn is_complete(&self, key: PageKey) -> bool {
        self.pages.contains_key(&key) && self.upload_progress(key).is_none()
    }

    /// How much of `key`'s upload is written, from 0 to 1, while it is
    /// under way.
    pub fn upload_progress(&self, key: PageKey) -> Option<f32> {
        self.uploads.iter().find_map(|upload| match upload {
            Upload::Page { key: k, upload, .. } if *k == key => Some(upload.progress()),
            _ => None,
        })
    }

    /// Whether any page shows a preview part.
    pub fn has_parts(&self) -> bool {
        !self.parts.is_empty()
    }

    /// Whether a page is being uploaded.
    pub fn is_uploading(&self) -> bool {
        self.uploads
            .iter()
            .any(|upload| matches!(upload, Upload::Page { .. }))
    }

    /// Starts writing a prepared page and its raster layers to the GPU;
    /// [`ReaderGpu::step_upload`] continues it. The page draws coarse once
    /// its coarsest level is written, and sharpens as finer ones are; a page
    /// already resident (another version of it) stays drawn until this one
    /// is complete instead.
    pub fn begin_upload(
        &mut self,
        device: &wgpu::Device,
        key: PageKey,
        version: u64,
        prepared: Box<PreparedPage>,
        layers: Vec<(usize, LayerImage)>,
    ) {
        let started = Instant::now();
        let mut upload = self.renderer.begin_upload(device, prepared);
        for (index, image) in layers {
            upload.add_layer(
                self.renderer
                    .begin_layer(device, index, image.rect, image.rgba, image.size),
            );
        }
        self.uploads.push_back(Upload::Page {
            key,
            version,
            upload: Box::new(upload),
            ms: started.elapsed().as_secs_f64() * 1000.0,
            begun: started,
            visible_ms: None,
        });
    }

    /// Starts writing the next part of `key`'s preview, unless the page
    /// itself is already on its way.
    pub fn begin_part(&mut self, device: &wgpu::Device, key: PageKey, prepared: Box<PreparedPage>) {
        if self.is_resident(key) {
            return;
        }
        let upload = Box::new(self.renderer.begin_upload(device, prepared));
        self.uploads.push_back(Upload::Part { key, upload });
    }

    /// Replaces raster layer `layer` of a resident page with a texture
    /// rasterized for the current view, once it is written.
    pub fn replace_layer(
        &mut self,
        device: &wgpu::Device,
        key: PageKey,
        layer: usize,
        image: LayerImage,
    ) {
        if self.pages.contains_key(&key) {
            let upload = self
                .renderer
                .begin_layer(device, layer, image.rect, image.rgba, image.size);
            self.uploads.push_back(Upload::Layer { key, upload });
        }
    }

    /// Writes up to `budget` more bytes of the first upload. A completed
    /// page replaces any older drawing of it and starts its overview when
    /// it is dense; then its timings are returned.
    pub fn step_upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        budget: u64,
    ) -> Option<UploadTimes> {
        let started = Instant::now();
        let done = match self.uploads.front_mut()? {
            Upload::Page {
                upload,
                ms,
                begun,
                visible_ms,
                ..
            } => {
                let done = upload.step(device, queue, &mut self.belt, budget);
                *ms += started.elapsed().as_secs_f64() * 1000.0;
                if visible_ms.is_none() && upload.ready_levels() > 0 {
                    *visible_ms = Some(begun.elapsed().as_secs_f64() * 1000.0);
                }
                done
            }
            Upload::Layer { upload, .. } => upload.step(device, queue, &mut self.belt, budget),
            Upload::Part { upload, .. } | Upload::Base { upload, .. } => {
                upload.step(device, queue, &mut self.belt, budget)
            }
        };
        if !done {
            return None;
        }
        match self.uploads.pop_front()? {
            Upload::Layer { key, upload } => {
                if let Some(resident) = self.pages.get_mut(&key) {
                    self.renderer.finish_layer(&mut resident.page, upload);
                }
                None
            }
            Upload::Part { key, upload } => {
                let page = self.renderer.finish_upload(*upload);
                if !self.is_resident(key) {
                    self.parts.entry(key).or_default().push(page);
                }
                None
            }
            Upload::Base {
                key,
                version,
                upload,
            } => {
                let page = self.renderer.finish_upload(*upload);
                // A base for a version no longer revealing waits for none.
                if self.keep_replaced.contains(&key) || self.retired.contains_key(&key) {
                    let newer = self
                        .bases
                        .get(&key)
                        .is_none_or(|(kept, _)| *kept <= version);
                    if newer {
                        self.bases.insert(key, (version, page));
                    }
                }
                None
            }
            Upload::Page {
                key,
                version,
                upload,
                ms,
                begun,
                visible_ms,
            } => {
                let started = Instant::now();
                // A page replaced by another drawing (its translation) drops
                // the overview being built for the old one.
                self.overviews.remove(&key);
                let page = self.renderer.finish_upload(*upload);
                self.parts.remove(&key);
                if page.wants_overview() {
                    let dimension = device
                        .limits()
                        .max_texture_dimension_2d
                        .min(OVERVIEW_DIMENSION);
                    if let Some(job) = self.renderer.begin_overview(device, &page, dimension) {
                        self.overviews.insert(key, job);
                    }
                }
                let replaced = self.pages.insert(
                    key,
                    Resident {
                        page,
                        version,
                        last_drawn: self.frame,
                    },
                );
                // A reveal already running keeps the oldest drawing: it
                // still shows every block not yet revealed.
                if let Some(replaced) = replaced
                    && self.keep_replaced.remove(&key)
                {
                    self.retired.entry(key).or_insert(replaced.page);
                }
                Some(UploadTimes {
                    cpu_ms: ms + started.elapsed().as_secs_f64() * 1000.0,
                    visible_ms: visible_ms.unwrap_or_default(),
                    complete_ms: begun.elapsed().as_secs_f64() * 1000.0,
                })
            }
        }
    }

    /// Renders one more tile of a pending overview, so building one never
    /// costs a long frame. Until it is done the page draws from vectors.
    pub fn step_overview(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(&key) = self.overviews.keys().next() else {
            return;
        };
        let (Some(job), Some(resident)) = (self.overviews.get_mut(&key), self.pages.get_mut(&key))
        else {
            self.overviews.remove(&key);
            return;
        };
        if self
            .renderer
            .continue_overview(device, queue, &mut resident.page, job, 1)
        {
            self.overviews.remove(&key);
        }
    }

    /// Whether an overview or an upload is under way, a step per frame.
    pub fn has_pending_work(&self) -> bool {
        !self.overviews.is_empty() || !self.uploads.is_empty()
    }

    /// Drops least recently drawn pages outside `keep` until the resident
    /// pages fit `budget`; returns the dropped pages.
    pub fn evict(&mut self, keep: &[PageKey], budget: u64) -> Vec<PageKey> {
        let mut dropped = Vec::new();
        while self.resident_bytes() > budget {
            let Some((&key, _)) = self
                .pages
                .iter()
                .filter(|(key, _)| !keep.contains(key))
                .min_by_key(|(_, resident)| resident.last_drawn)
            else {
                break;
            };
            self.pages.remove(&key);
            self.overviews.remove(&key);
            self.retired.remove(&key);
            self.bases.remove(&key);
            dropped.push(key);
        }
        dropped
    }

    /// Drops every page of a closed tab.
    pub fn drop_tab(&mut self, tab: u64) {
        self.pages.retain(|key, _| key.tab != tab);
        self.retired.retain(|key, _| key.tab != tab);
        self.bases.retain(|key, _| key.tab != tab);
        self.keep_replaced.retain(|key| key.tab != tab);
        self.parts.retain(|key, _| key.tab != tab);
        self.overviews.retain(|key, _| key.tab != tab);
        self.uploads.retain(|upload| upload.key().tab != tab);
        if let Some(view) = self.views.remove(&tab) {
            self.orphans.insert(tab, (view.image().clone(), self.frame));
        }
        self.cards.remove(&tab);
    }

    /// Draws `tab`'s last view, at most `max_width` wide, into its card
    /// for the book switcher. Returns the card's image, its size, and
    /// whether the image is new (it changed size or was not there);
    /// `None` without a view.
    pub fn capture_card(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tab: u64,
        max_width: u32,
    ) -> Option<(wgpu::TextureView, [u32; 2], bool)> {
        let view = self.views.get(&tab)?;
        let shown = view.shown;
        if shown[0] == 0 || shown[1] == 0 {
            return None;
        }
        let width = shown[0].min(max_width).max(1);
        let height = ((width as f32 * shown[1] as f32 / shown[0] as f32).round() as u32).max(1);
        let size = [width, height];
        let target = view.target.size();
        let prepared = self.effects.prepare(
            device,
            glyphst_effects::SHRINK,
            &EffectInputs {
                from: view.image_view(),
                to: view.image_view(),
                resolution: [width as f32, height as f32],
                pointer: None,
                time: 0.0,
                progress: 0.0,
                direction: 1.0,
                params: [0.0; 4],
                opacity: 1.0,
                extent: [
                    shown[0] as f32 / target[0] as f32,
                    shown[1] as f32 / target[1] as f32,
                ],
                origin: None,
                seed: 0.0,
            },
        )?;
        let new = self.cards.get(&tab).is_none_or(|card| card.size != size);
        if new {
            self.cards.insert(tab, snapshot(device, self.format, size));
        }
        let card = &self.cards[&tab];
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = clear_pass(&mut encoder, &card.view, "switcher_card");
            self.effects.draw(&prepared, &mut pass);
        }
        queue.submit([encoder.finish()]);
        Some((card.view.clone(), size, new))
    }

    fn resident_bytes(&self) -> u64 {
        self.pages
            .values()
            .map(|resident| resident.page.gpu_bytes)
            .chain(self.retired.values().map(|page| page.gpu_bytes))
            .chain(self.bases.values().map(|(_, page)| page.gpu_bytes))
            .sum()
    }

    /// "overview" or "level N" for a page at `scale`.
    pub fn source(&self, key: PageKey, scale: f32) -> Option<String> {
        let page = &self.pages.get(&key)?.page;
        Some(match page.overview_scale() {
            Some(overview) if scale <= overview => "overview".into(),
            _ => format!("level {}", page.level_for_scale(scale)),
        })
    }

    /// The view of `tab` with a target of `size`, made or remade.
    fn view(&mut self, device: &wgpu::Device, tab: u64, size: [u32; 2]) -> &mut ViewState {
        let format = self.format;
        if self
            .views
            .get(&tab)
            .is_none_or(|view| view.target.size() != size)
        {
            self.targets_made += 1;
        }
        let view = self.views.entry(tab).or_insert_with(|| ViewState {
            target: OffscreenTarget::new(device, format, size, VIEW_TARGET_USAGE),
            snapshot: None,
            tinted: None,
            shows_tinted: false,
            prepared: Vec::new(),
            last_drawn: 0,
            shown: size,
        });
        if view.target.size() != size {
            view.target = OffscreenTarget::new(device, format, size, VIEW_TARGET_USAGE);
        }
        view
    }
}

const VIEW_TARGET_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::TEXTURE_BINDING.union(wgpu::TextureUsages::COPY_SRC);

/// A texture for a transition's outgoing image.
fn snapshot(device: &wgpu::Device, format: wgpu::TextureFormat, size: [u32; 2]) -> Snapshot {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("view_snapshot"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    Snapshot {
        texture,
        view,
        size,
    }
}

/// A render pass that clears `view` to transparent.
fn clear_pass<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    label: &str,
) -> wgpu::RenderPass<'e> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    })
}

/// The per-frame paint callback of a document view.
pub struct ViewCallback {
    pub rect: egui::Rect,
    /// The image the pages draw into, in pixels (`target_size`); `rect`
    /// shows its top-left part.
    pub target: [u32; 2],
    pub tab: u64,
    /// Every visible page. Paper goes only under pages that can be drawn:
    /// one still loading shows its generation over the background instead
    /// of a blank sheet (frame 02b).
    pub draws: Vec<PageDraw>,
    pub page_color: [f32; 4],
    pub transition: Option<TransitionUse>,
    /// The tint over the pages (an overlay effect), if any.
    pub overlay: Option<EffectUse>,
    /// Seconds for animated effects.
    pub time: f32,
    pub pointer: Option<[f32; 2]>,
    /// Pages revealing their translation over the drawing they replace.
    pub reveals: Vec<PageReveal>,
    /// Minimum stroke width floor in device pixels (`0.0` = off).
    pub min_stroke_width_px: f32,
}

impl ViewCallback {
    fn paper_vertices(&self, size: [u32; 2], drawable: impl Fn(usize) -> bool) -> Vec<u8> {
        let clip = |x: f32, y: f32| {
            [
                x / size[0] as f32 * 2.0 - 1.0,
                1.0 - y / size[1] as f32 * 2.0,
            ]
        };
        self.draws
            .iter()
            .filter(|draw| drawable(draw.page))
            .flat_map(|draw| {
                let [x0, y0, x1, y1] = draw.paper;
                let (a, b, c, d) = (clip(x0, y0), clip(x1, y0), clip(x0, y1), clip(x1, y1));
                [a, b, c, c, b, d]
            })
            .flat_map(|[x, y]| x.to_ne_bytes().into_iter().chain(y.to_ne_bytes()))
            .collect()
    }
}

impl ViewCallback {
    /// Clip-space triangles over page rectangles (by page), from each
    /// page's camera; turned pages give turned quads.
    fn quad_vertices<'a>(
        &self,
        size: [u32; 2],
        rects: impl Iterator<Item = (usize, &'a PageRect)>,
    ) -> Vec<u8> {
        let clip = |[x, y]: [f32; 2]| {
            [
                x / size[0] as f32 * 2.0 - 1.0,
                1.0 - y / size[1] as f32 * 2.0,
            ]
        };
        rects
            .filter_map(|(page, rect)| {
                let draw = self.draws.iter().find(|draw| draw.page == page)?;
                let [x0, y0, x1, y1] = *rect;
                let corner = |x, y| clip(draw.camera.to_pixels([x, y]));
                let (a, b, c, d) = (
                    corner(x0, y0),
                    corner(x1, y0),
                    corner(x0, y1),
                    corner(x1, y1),
                );
                Some([a, b, c, c, b, d])
            })
            .flatten()
            .flat_map(|[x, y]| x.to_ne_bytes().into_iter().chain(y.to_ne_bytes()))
            .collect()
    }
}

/// A vertex buffer of `bytes` (two f32 a vertex) and its vertex count.
fn vertex_buffer(device: &wgpu::Device, label: &str, bytes: &[u8]) -> Option<(wgpu::Buffer, u32)> {
    (!bytes.is_empty()).then(|| {
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: bytes,
            usage: wgpu::BufferUsages::VERTEX,
        });
        (buffer, (bytes.len() / 8) as u32)
    })
}

impl CallbackTrait for ViewCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(gpu) = resources.get_mut::<ReaderGpu>() else {
            return Vec::new();
        };
        let started = Instant::now();
        let size = pixel_size(self.rect, screen.pixels_per_point);
        let target = [self.target[0].max(size[0]), self.target[1].max(size[1])];
        // The part of the target the pane shows, for the effects.
        let extent = [
            size[0] as f32 / target[0] as f32,
            size[1] as f32 / target[1] as f32,
        ];
        let frame = gpu.frame;
        let mut encoder = device.create_command_encoder(&Default::default());

        // A transition's first frame keeps the outgoing view (another tab's
        // last image, this view's before a turn, or what a transition
        // running when this one started showed) before the new one replaces
        // it; without one of this size the outgoing view is empty.
        enum Outgoing {
            Copy(wgpu::Texture),
            Draw(PreparedEffect),
            Clear,
        }
        let capture = self.transition.as_ref().and_then(|t| t.capture.clone());
        let resolution = [size[0] as f32, size[1] as f32];
        let outgoing = capture.as_ref().map(|capture| match capture {
            // A closed tab's last image first: a callback queued before
            // the close may have made its view again, empty.
            Capture::View(from) => gpu
                .orphans
                .get(from)
                .filter(|(image, _)| [image.width(), image.height()] == target)
                .map(|(image, _)| image.clone())
                .or_else(|| {
                    gpu.views
                        .get(from)
                        .filter(|view| view.target.size() == target)
                        .map(|view| view.image().clone())
                })
                .map_or(Outgoing::Clear, Outgoing::Copy),
            Capture::Composite {
                tab,
                effect,
                progress,
                direction,
                origin,
                seed,
                reversed,
            } => gpu
                .views
                .get(tab)
                .filter(|view| view.target.size() == target)
                .and_then(|view| {
                    let snapshot = view.snapshot.as_ref().filter(|s| s.size == target)?;
                    let (from, to) = if *reversed {
                        (view.image_view(), &snapshot.view)
                    } else {
                        (&snapshot.view, view.image_view())
                    };
                    gpu.effects.prepare(
                        device,
                        &effect.id,
                        &EffectInputs {
                            from,
                            to,
                            resolution,
                            pointer: None,
                            time: self.time,
                            progress: *progress,
                            direction: *direction,
                            params: effect.params,
                            opacity: 1.0,
                            extent,
                            origin: *origin,
                            seed: *seed,
                        },
                    )
                })
                .map_or(Outgoing::Clear, Outgoing::Draw),
            Capture::Clear => Outgoing::Clear,
        });
        let format = gpu.format;
        let view = gpu.view(device, self.tab, target);
        view.last_drawn = frame;
        view.shown = size;
        if let Some(outgoing) = outgoing {
            if view
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.size != target)
            {
                view.snapshot = Some(snapshot(device, format, target));
            }
            let snapshot = view.snapshot.as_ref().expect("made above");
            let snapshot_view = snapshot.view.clone();
            match outgoing {
                Outgoing::Copy(texture) => encoder.copy_texture_to_texture(
                    texture.as_image_copy(),
                    snapshot.texture.as_image_copy(),
                    wgpu::Extent3d {
                        width: target[0],
                        height: target[1],
                        depth_or_array_layers: 1,
                    },
                ),
                Outgoing::Draw(prepared) => {
                    let mut pass = clear_pass(&mut encoder, &snapshot_view, "composite_snapshot");
                    // The pane's part only, as the view draws it.
                    pass.set_viewport(0.0, 0.0, resolution[0], resolution[1], 0.0, 1.0);
                    gpu.effects.draw(&prepared, &mut pass);
                }
                Outgoing::Clear => {
                    clear_pass(&mut encoder, &snapshot_view, "clear_snapshot");
                }
            }
        }

        queue.write_buffer(
            &gpu.paper_color,
            0,
            bytemuck_color(self.page_color).as_slice(),
        );
        let paper = self.paper_vertices(target, |page| {
            gpu.is_drawable(PageKey {
                tab: self.tab,
                page,
            })
        });
        // Two f32 coordinates a vertex.
        let paper_vertices = (paper.len() / 8) as u32;
        let paper = (!paper.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("paper"),
                contents: &paper,
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        // Reveals: the unresolved characters to mask, the resolved ones
        // inside them, and the blocks still holding their original.
        let rects = |of: fn(&PageReveal) -> &Vec<PageRect>| {
            self.reveals
                .iter()
                .flat_map(move |reveal| of(reveal).iter().map(move |rect| (reveal.page, rect)))
        };
        let marks = vertex_buffer(
            device,
            "reveal marks",
            &self.quad_vertices(target, rects(|reveal| &reveal.mask)),
        );
        let unmarks = vertex_buffer(
            device,
            "reveal unmarks",
            &self.quad_vertices(target, rects(|reveal| &reveal.unmask)),
        );

        let mut stats = DrawStats::default();
        let ReaderGpu {
            views,
            pages,
            retired,
            bases,
            parts,
            uploads,
            renderer,
            effects,
            paper: paper_pipeline,
            paper_bind_group,
            format,
            ..
        } = gpu;
        let Some(view) = views.get_mut(&self.tab) else {
            return Vec::new();
        };
        let full = view.target.size();
        {
            let mut pass = view
                .target
                .begin_pass(&mut encoder, wgpu::Color::TRANSPARENT);
            if let Some(paper) = &paper {
                pass.set_pipeline(paper_pipeline);
                pass.set_bind_group(0, &*paper_bind_group, &[]);
                pass.set_vertex_buffer(0, paper.slice(..));
                pass.draw(0..paper_vertices, 0..1);
            }
            // Unresolved characters keep the pages out: only their bases
            // draw there.
            if let Some((marks, count)) = &marks {
                renderer.mark(&mut pass, marks, *count, true);
            }
            if let Some((unmarks, count)) = &unmarks {
                renderer.mark(&mut pass, unmarks, *count, false);
            }
            for draw in &self.draws {
                let key = PageKey {
                    tab: self.tab,
                    page: draw.page,
                };
                let page = match pages.get_mut(&key) {
                    Some(resident) => {
                        resident.last_drawn = frame;
                        Some(&resident.page)
                    }
                    None => partial_page(uploads, key),
                };
                // A page still loading draws its preview's parts in order.
                let drawn: &[GpuPage] = match page {
                    Some(page) => std::slice::from_ref(page),
                    None => parts.get(&key).map_or(&[], Vec::as_slice),
                };
                for page in drawn {
                    let options = DrawOptions {
                        min_stroke_width_px: self.min_stroke_width_px,
                        ..DrawOptions::default()
                    };
                    let page_stats =
                        renderer.draw_with(queue, page, &draw.camera, options, &mut pass);
                    stats.draw_calls += page_stats.draw_calls;
                    stats.triangles += page_stats.triangles;
                    stats.segments += page_stats.segments;
                    stats.used_overview |= page_stats.used_overview;
                }
            }
            // Revealing pages: their bases in the masked characters (and
            // with Reduce motion the translation fading in over them), then
            // the mask cleared; blocks not started show their original, and
            // originals fade out. Page draws leave their last batch's
            // scissor set.
            for reveal in &self.reveals {
                let key = PageKey {
                    tab: self.tab,
                    page: reveal.page,
                };
                let Some(draw) = self.draws.iter().find(|draw| draw.page == reveal.page) else {
                    continue;
                };
                let mut add = |page_stats: DrawStats| {
                    stats.draw_calls += page_stats.draw_calls;
                    stats.triangles += page_stats.triangles;
                };
                if !reveal.mask.is_empty()
                    && let Some((_, base)) = bases.get(&key)
                {
                    let options = DrawOptions {
                        stencil: STENCIL_REVEAL_BIT,
                        min_stroke_width_px: self.min_stroke_width_px,
                        ..DrawOptions::default()
                    };
                    add(renderer.draw_with(queue, base, &draw.camera, options, &mut pass));
                }
                if let Some(resident) = pages.get(&key) {
                    for (slot, (area, opacity)) in (1..).zip(&reveal.fade_in) {
                        let options = DrawOptions {
                            clip: Some(*area),
                            opacity: *opacity,
                            stencil: STENCIL_REVEAL_BIT,
                            slot,
                            min_stroke_width_px: self.min_stroke_width_px,
                        };
                        add(renderer.draw_with(
                            queue,
                            &resident.page,
                            &draw.camera,
                            options,
                            &mut pass,
                        ));
                    }
                }
            }
            pass.set_scissor_rect(0, 0, full[0], full[1]);
            if let Some((marks, count)) = &marks {
                renderer.mark(&mut pass, marks, *count, false);
            }
            for reveal in &self.reveals {
                let key = PageKey {
                    tab: self.tab,
                    page: reveal.page,
                };
                let (Some(old), Some(draw)) = (
                    retired.get(&key),
                    self.draws.iter().find(|draw| draw.page == reveal.page),
                ) else {
                    continue;
                };
                // Held blocks share a slot: their drawings are alike.
                let held = reveal.hold.iter().map(|area| (0, area, 1.0));
                let fading = (1..)
                    .zip(&reveal.fade_out)
                    .map(|(slot, (area, opacity))| (slot, area, *opacity));
                for (slot, area, opacity) in held.chain(fading) {
                    if opacity <= 0.0 {
                        continue;
                    }
                    let options = DrawOptions {
                        clip: Some(*area),
                        opacity,
                        slot,
                        min_stroke_width_px: self.min_stroke_width_px,
                        ..DrawOptions::default()
                    };
                    let page_stats =
                        renderer.draw_with(queue, old, &draw.camera, options, &mut pass);
                    stats.draw_calls += page_stats.draw_calls;
                    stats.triangles += page_stats.triangles;
                }
            }
        }

        // The tint, drawn from the pages into the view's tinted image.
        let tint = self.overlay.as_ref().and_then(|overlay| {
            let inputs = EffectInputs {
                from: view.target.view(),
                to: view.target.view(),
                resolution,
                pointer: self.pointer,
                time: self.time,
                progress: 0.0,
                direction: 1.0,
                params: overlay.params,
                opacity: 1.0,
                extent,
                origin: None,
                seed: 0.0,
            };
            effects.prepare(device, &overlay.id, &inputs)
        });
        view.shows_tinted = tint.is_some();
        if let Some(tint) = tint {
            if view
                .tinted
                .as_ref()
                .is_none_or(|tinted| tinted.size != target)
            {
                view.tinted = Some(snapshot(device, *format, target));
            }
            let tinted = view.tinted.as_ref().expect("made above");
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("page_tint"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &tinted.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            // The pane's part only, where the pages are.
            pass.set_viewport(0.0, 0.0, size[0] as f32, size[1] as f32, 0.0, 1.0);
            effects.draw(&tint, &mut pass);
        }
        let image = match (&view.tinted, view.shows_tinted) {
            (Some(tinted), true) => &tinted.view,
            _ => view.target.view(),
        };
        let prepare = |id: &str,
                       fallback: &str,
                       from: &wgpu::TextureView,
                       to: &wgpu::TextureView,
                       transition: Option<&TransitionUse>| {
            let effect_inputs = EffectInputs {
                from,
                to,
                resolution,
                pointer: self.pointer,
                time: self.time,
                progress: transition.map_or(0.0, |t| t.progress),
                direction: transition.map_or(1.0, |t| t.direction),
                params: transition.map_or([0.0; 4], |t| t.effect.params),
                opacity: 1.0,
                extent,
                origin: transition.and_then(|t| t.origin),
                seed: transition.map_or(0.0, |t| t.seed),
            };
            effects
                .prepare(device, id, &effect_inputs)
                .or_else(|| effects.prepare(device, fallback, &effect_inputs))
        };
        let content = match (&self.transition, &view.snapshot) {
            // The snapshot is window-sized, like the view's target.
            (Some(transition), Some(snapshot)) if snapshot.size == target => {
                let (from, to) = if transition.reversed {
                    (image, &snapshot.view)
                } else {
                    (&snapshot.view, image)
                };
                prepare(&transition.effect.id, PRESENT, from, to, Some(transition))
            }
            _ => prepare(PRESENT, PRESENT, image, image, None),
        };
        view.prepared = content.into_iter().collect();
        // Every pane adds to the frame's statistics.
        gpu.stats.encode_ms += started.elapsed().as_secs_f64() * 1000.0;
        gpu.stats.draw.draw_calls += stats.draw_calls;
        gpu.stats.draw.triangles += stats.triangles;
        gpu.stats.draw.segments += stats.segments;
        gpu.stats.draw.used_overview |= stats.used_overview;
        gpu.stats.resident = gpu.pages.len();
        gpu.stats.gpu_bytes = gpu.resident_bytes();
        vec![encoder.finish()]
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        if let Some(gpu) = resources.get::<ReaderGpu>()
            && let Some(view) = gpu.views.get(&self.tab)
        {
            for prepared in &view.prepared {
                gpu.effects.draw(prepared, pass);
            }
        }
    }
}

/// A sample page for previews, `index` 0 or 1: a page with a heading and
/// text lines, or a warmer one with a picture, on a transparent margin.
fn sample_page(device: &wgpu::Device, queue: &wgpu::Queue, index: usize) -> wgpu::TextureView {
    const SIZE: [u32; 2] = [320, 200];
    let mut rgba = vec![0u8; (SIZE[0] * SIZE[1] * 4) as usize];
    let (paper, accent) = if index == 0 {
        ([255, 255, 255], [37, 99, 235])
    } else {
        ([253, 246, 227], [217, 119, 6])
    };
    let mut fill = |x0: u32, y0: u32, x1: u32, y1: u32, rgb: [u8; 3]| {
        for y in y0..y1.min(SIZE[1]) {
            for x in x0..x1.min(SIZE[0]) {
                let i = ((y * SIZE[0] + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
    };
    fill(90, 14, 230, 186, paper);
    fill(104, 28, 190, 38, accent);
    let first_line = if index == 0 {
        52
    } else {
        // A picture above the text.
        fill(104, 50, 216, 104, accent);
        114
    };
    for (line, y) in (first_line..174).step_by(10).enumerate() {
        let end = if line % 4 == 3 { 170 } else { 216 };
        fill(104, y, end, y + 4, [120, 120, 128]);
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("sample_page"),
        size: wgpu::Extent3d {
            width: SIZE[0],
            height: SIZE[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        texture.as_image_copy(),
        &rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(SIZE[0] * 4),
            rows_per_image: Some(SIZE[1]),
        },
        wgpu::Extent3d {
            width: SIZE[0],
            height: SIZE[1],
            depth_or_array_layers: 1,
        },
    );
    texture.create_view(&Default::default())
}

/// A live preview of an effect in a card of the effects manager.
pub struct PreviewCallback {
    pub rect: egui::Rect,
    /// Unique among this frame's previews.
    pub key: String,
    pub effect: EffectUse,
    pub kind: glyphst_effects::EffectKind,
    /// Seconds for animated effects; transitions loop on it.
    pub time: f32,
}

impl CallbackTrait for PreviewCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        use glyphst_effects::EffectKind;
        let Some(gpu) = resources.get_mut::<ReaderGpu>() else {
            return Vec::new();
        };
        // Random shows each transition in turn, a cycle each.
        const RANDOM_CYCLE: f32 = 1.6;
        let (effect, time) = if self.effect.id == glyphst_effects::RANDOM {
            let pool: Vec<&glyphst_effects::EffectDef> = gpu
                .effects
                .defs()
                .filter(|def| def.kind == EffectKind::Transition && !def.hidden)
                .collect();
            let turn = (self.time / RANDOM_CYCLE).max(0.0) as usize;
            match pool.get(turn % pool.len().max(1)) {
                Some(def) => (
                    EffectUse {
                        id: def.id.clone(),
                        params: def.default_params(),
                    },
                    self.time % RANDOM_CYCLE,
                ),
                None => (self.effect.clone(), self.time),
            }
        } else {
            (self.effect.clone(), self.time)
        };
        let def = gpu.effects.find(&effect.id);
        let image = def.is_some_and(|def| def.image);
        // Transitions run, then hold the incoming page a moment.
        let duration = def
            .map_or(0.3, |def| def.duration_ms as f32 / 1000.0)
            .max(0.05);
        let progress = if self.effect.id == glyphst_effects::RANDOM {
            (time / duration).min(1.0)
        } else {
            (time % (duration + 0.9) / duration).min(1.0)
        };
        let (from, to) = match (self.kind, &gpu.wallpaper) {
            (EffectKind::Transition, _) => (&gpu.samples[0], &gpu.samples[1]),
            (EffectKind::Overlay, _) => (&gpu.samples[0], &gpu.samples[0]),
            (EffectKind::Background, Some(wallpaper)) if image => (wallpaper, wallpaper),
            (EffectKind::Background, _) => (&gpu.blank, &gpu.blank),
        };
        let size = pixel_size(self.rect, screen.pixels_per_point);
        let inputs = EffectInputs {
            from,
            to,
            resolution: [size[0] as f32, size[1] as f32],
            pointer: None,
            time: self.time,
            progress,
            direction: 1.0,
            params: effect.params,
            opacity: 1.0,
            extent: [1.0; 2],
            origin: None,
            seed: 0.0,
        };
        match gpu.effects.prepare(device, &effect.id, &inputs) {
            Some(prepared) => gpu.previews.insert(self.key.clone(), prepared),
            None => gpu.previews.remove(&self.key),
        };
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        if let Some(gpu) = resources.get::<ReaderGpu>()
            && let Some(prepared) = gpu.previews.get(&self.key)
        {
            gpu.effects.draw(prepared, pass);
        }
    }
}

/// The per-frame paint callback of the stage's background.
pub struct BackdropCallback {
    pub rect: egui::Rect,
    pub background: EffectUse,
    /// Seconds for animated effects.
    pub time: f32,
    /// The pointer in stage pixels.
    pub pointer: Option<[f32; 2]>,
    /// How opaque it is drawn: the window's opacity.
    pub opacity: f32,
    /// A switch from a book with another background, under way.
    pub sweep: Option<Sweep>,
}

/// A book switch's transition over the backdrop: both backgrounds drawn
/// live, blended by the switch's effect where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Sweep {
    /// The other side's background.
    pub other: EffectUse,
    pub effect: EffectUse,
    pub progress: f32,
    pub direction: f32,
    /// In backdrop pixels.
    pub origin: Option<[f32; 2]>,
    pub seed: f32,
    /// Played back: `other` is the incoming side.
    pub reversed: bool,
}

impl CallbackTrait for BackdropCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(gpu) = resources.get_mut::<ReaderGpu>() else {
            return Vec::new();
        };
        // The backdrop is the stage's first callback: a new frame for the
        // pages' and views' last use, and for the statistics.
        gpu.frame += 1;
        let frame = gpu.frame;
        gpu.orphans
            .retain(|_, (_, closed)| frame <= *closed + ORPHAN_KEEP_FRAMES);
        gpu.views
            .retain(|_, view| frame - view.last_drawn <= VIEW_KEEP_FRAMES);
        gpu.stats = FrameStats::default();
        let size = pixel_size(self.rect, screen.pixels_per_point);
        let resolution = [size[0] as f32, size[1] as f32];
        // A background's draw: backgrounds that draw the wallpaper get it
        // as their input.
        let draw = |gpu: &ReaderGpu, background: &EffectUse, opacity: f32| {
            let image = gpu
                .effects
                .find(&background.id)
                .is_some_and(|def| def.image);
            let input = match (&gpu.wallpaper, image) {
                (Some(wallpaper), true) => wallpaper,
                _ => &gpu.blank,
            };
            let inputs = EffectInputs {
                from: input,
                to: input,
                resolution,
                pointer: self.pointer,
                time: self.time,
                progress: 0.0,
                direction: 1.0,
                params: background.params,
                opacity,
                extent: [1.0; 2],
                origin: None,
                seed: 0.0,
            };
            gpu.effects
                .prepare(device, &background.id, &inputs)
                .or_else(|| gpu.effects.prepare(device, SOLID, &inputs))
        };
        let Some(sweep) = &self.sweep else {
            gpu.sweep = None;
            gpu.backdrop = draw(gpu, &self.background, self.opacity);
            return Vec::new();
        };
        // Each background into its own image, then the switch's effect
        // between them (drawn opaque: the images carry the opacity).
        if gpu
            .sweep
            .as_ref()
            .is_none_or(|images| images[0].size != size)
        {
            gpu.sweep = Some([
                snapshot(device, gpu.format, size),
                snapshot(device, gpu.format, size),
            ]);
        }
        let [other_image, own_image] = gpu
            .sweep
            .as_ref()
            .map(|[a, b]| [a.view.clone(), b.view.clone()])
            .expect("made above");
        let mut encoder = device.create_command_encoder(&Default::default());
        for (background, image) in [(&sweep.other, &other_image), (&self.background, &own_image)] {
            if let Some(prepared) = draw(gpu, background, self.opacity) {
                let mut pass = clear_pass(&mut encoder, image, "sweep_background");
                gpu.effects.draw(&prepared, &mut pass);
            }
        }
        let (from, to) = if sweep.reversed {
            (&own_image, &other_image)
        } else {
            (&other_image, &own_image)
        };
        gpu.backdrop = gpu.effects.prepare(
            device,
            &sweep.effect.id,
            &EffectInputs {
                from,
                to,
                resolution,
                pointer: None,
                time: self.time,
                progress: sweep.progress,
                direction: sweep.direction,
                params: sweep.effect.params,
                opacity: 1.0,
                extent: [1.0; 2],
                origin: sweep.origin,
                seed: sweep.seed,
            },
        );
        vec![encoder.finish()]
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        if let Some(gpu) = resources.get::<ReaderGpu>()
            && let Some(backdrop) = &gpu.backdrop
        {
            gpu.effects.draw(backdrop, pass);
        }
    }
}

fn bytemuck_color(color: [f32; 4]) -> Vec<u8> {
    color
        .iter()
        .flat_map(|channel| channel.to_ne_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_pixel_size_rounds_edges_like_egui() {
        let rect = egui::Rect::from_min_max(egui::pos2(10.3, 0.0), egui::pos2(110.6, 50.0));
        assert_eq!(pixel_size(rect, 1.5), [151, 75]);
        assert_eq!(pixel_size(egui::Rect::NOTHING, 1.0), [1, 1]);
    }

    #[test]
    fn every_pane_size_draws_into_the_window_sized_target() {
        for width in (900..=1600).step_by(20) {
            assert_eq!(target_size([width, 800], [1600, 1000]), [1600, 1000]);
        }
        // A pane larger than the window (while it shrinks) keeps its size.
        assert_eq!(target_size([1700, 800], [1600, 1000]), [1700, 1000]);
    }
}
