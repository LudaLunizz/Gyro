// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-only

//! Gyro: a small 3D file viewer.

mod load;
mod render;

use eframe::egui::{self, Align2, Color32, FontId, Key, PointerButton, Sense, Vec2};
use eframe::{egui_glow, glow, glow::HasContext as _};
use std::f32::consts::FRAC_PI_2;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

type M4 = [f32; 16]; // column-major, as OpenGL wants it
/// The file, its time when reading began and what came of reading it; None when the open dialog
/// was closed.
type Loaded = Option<(PathBuf, Option<SystemTime>, Result<(load::Mesh, load::Measure), String>)>;

/// The viewer's background, top and bottom: a soft studio gradient, light enough that black
/// materials still stand out. Thumbnails get it too (`backdrop`).
const BG: [[u8; 3]; 2] = [[82, 86, 94], [38, 40, 44]];
/// Files draws a checkerboard behind see-through thumbnails; covering 55% of it with the
/// background leaves the blocks visible at 45%.
const BACKDROP: f32 = 0.55;
const FOV: f32 = 0.8; // vertical, radians
const HOME: View = View {
    yaw: -0.6,
    pitch: 0.45,
    dist: 2.8,
    pan: Vec2::ZERO,
};
/// Number keys and the side of the model they turn to the screen; 0 is the start view.
const VIEWS: [(Key, f32, f32); 4] = [
    (Key::Num0, HOME.yaw, HOME.pitch),
    (Key::Num1, 0.0, 0.0),        // front
    (Key::Num2, -FRAC_PI_2, 0.0), // right side
    (Key::Num3, 0.0, FRAC_PI_2),  // top
];

fn main() -> eframe::Result {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    // an unknown option would otherwise be taken for a file and open the window
    if let Some(a) = args.first().and_then(|a| a.to_str())
        && a.starts_with('-')
        && !matches!(a, "--check" | "--thumbnail")
        && !Path::new(a).exists()
    {
        if a == "--version" || a == "-V" {
            println!("gyro {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        println!("usage: gyro [FILE | FOLDER]\n       gyro --check FILE...\n       gyro --thumbnail FILE OUT.png SIZE");
        std::process::exit(if a == "--help" || a == "-h" { 0 } else { 2 });
    }
    if args.first().is_some_and(|a| a.as_os_str() == "--check") {
        if args.len() < 2 {
            eprintln!("usage: gyro --check FILE...");
            std::process::exit(2);
        }
        let mut failed = false;
        for p in &args[1..] {
            match load::load(p) {
                Ok(m) => {
                    let s = m.size();
                    println!(
                        "{:<5} {:>9} triangles  {:.2} x {:.2} x {:.2} {}  {}  {}{}",
                        if m.note.is_empty() { "ok" } else { "part" },
                        m.idx.len() / 3,
                        s[0],
                        s[1],
                        s[2],
                        m.unit,
                        m.measure().text(m.unit),
                        p.display(),
                        if m.note.is_empty() { String::new() } else { format!("  ({})", m.note) }
                    );
                }
                Err(e) => {
                    failed = true;
                    println!("FAIL  {e}  {}", p.display());
                }
            }
        }
        std::process::exit(failed as i32);
    }
    if args.first().is_some_and(|a| a.as_os_str() == "--thumbnail") {
        let [_, src, out, size] = &args[..] else {
            eprintln!("usage: gyro --thumbnail FILE OUT.png SIZE");
            std::process::exit(2);
        };
        if let Err(e) = thumbnail(src, out, size) {
            eprintln!("gyro: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // a converter stuck on one file must not keep the spinner going for ever
    load::CONVERT_SECS.store(600, Ordering::Relaxed);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Gyro")
            .with_app_id("gyro")
            .with_inner_size([1100.0, 750.0]),
        depth_buffer: 24,
        multisampling: 4,
        ..Default::default()
    };
    eframe::run_native(
        "Gyro",
        options,
        Box::new(|cc| Ok(Box::new(Gyro::new(cc, args.into_iter().next())?))),
    )
}

/// File-manager thumbnails (gyro.thumbnailer): the model drawn as the app first shows it.
fn thumbnail(src: &Path, out: &Path, size: &Path) -> Result<(), String> {
    let size = size
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|s| (16..=2048).contains(s))
        .ok_or("thumbnail size must be 16 to 2048")?;
    // a converter stuck on one file must not hold up the file manager for long
    load::CONVERT_SECS.store(120, Ordering::Relaxed);
    backdrop(picture(src, size)?.into_rgba8())
        .save_with_format(out, image::ImageFormat::Png)
        .map_err(|e| format!("{}: {e}", out.display()))
}

/// The model drawn as the app first shows it, at most `size` pixels wide and high, on a clear
/// background: for file-manager thumbnails and the folder view's tiles.
fn picture(src: &Path, size: u32) -> Result<image::DynamicImage, String> {
    // load guards its readers; the saved picture's zip and PNG reads and the drawing need it too,
    // or one bad file stops the folder view's worker and its tiles wait forever
    std::panic::catch_unwind(|| draw(src, size))
        .unwrap_or_else(|_| Err("Gyro could not draw this file (it crashed)".into()))
}

fn draw(src: &Path, size: u32) -> Result<image::DynamicImage, String> {
    Ok(match load::load(src) {
        Ok(m) if m.note.is_empty() => render::thumbnail(&m, size).into(),
        // a design SolidCraft cannot (fully) rebuild here still has the picture SolidCraft saved with it
        // (a broken saved picture falls back to the model, as far as it was read)
        res => match (load::saved_preview(src).and_then(|p| image::load_from_memory(&p).ok()), res) {
            (Some(img), _) => {
                // the file manager asks for at most size × size; SolidCraft saves wider pictures
                if img.width() > size || img.height() > size {
                    img.resize(size, size, image::imageops::FilterType::Triangle)
                } else {
                    img
                }
            }
            (None, Ok(m)) => render::thumbnail(&m, size).into(),
            (None, Err(e)) => return Err(e),
        },
    })
}

/// `img` over the viewer's background at `BACKDROP` opacity (straight alpha, as PNG stores it).
fn backdrop(mut img: image::RgbaImage) -> image::RgbaImage {
    let h = img.height() as f32;
    for (_, y, p) in img.enumerate_pixels_mut() {
        let t = (y as f32 + 0.5) / h;
        let a = p[3] as f32 / 255.0;
        let k = BACKDROP * (1.0 - a); // the background's share of this pixel
        for c in 0..3 {
            let bg = BG[0][c] as f32 + (BG[1][c] as f32 - BG[0][c] as f32) * t;
            p[c] = ((p[c] as f32 * a + bg * k) / (a + k)).round() as u8;
        }
        p[3] = ((a + k) * 255.0).round() as u8;
    }
    img
}

#[derive(Clone, Copy)]
struct View {
    yaw: f32,
    pitch: f32,
    dist: f32,
    pan: Vec2,
}

/// What is on screen now.
struct Shown {
    name: String,
    path: PathBuf,
    tris: usize,
    min: [f32; 3],
    max: [f32; 3],
    unit: &'static str,
    z_up: bool,
    /// Volume and area, or the holes (`load::Measure::text`).
    measure: String,
}

/// A tile's size in points; its picture has that many pixels on a normal screen.
const TILE: f32 = 200.0;

/// The folder view (key F): every 3D file in a folder as a tile with its picture.
struct Folder {
    dir: PathBuf,
    files: Vec<PathBuf>,
    /// The files' times when the pictures were started: a file saved since is drawn again.
    times: Vec<Option<SystemTime>>,
    /// Tells the picture worker to stop: set when this folder view is replaced.
    stop: Arc<AtomicBool>,
    /// Each file's picture, or why it has none; None while it is still being drawn.
    pics: Vec<Option<Result<egui::TextureHandle, String>>>,
    /// The pictures, from one worker thread, in file order.
    rx: mpsc::Receiver<(usize, Result<egui::ColorImage, String>)>,
    /// The tile being turned.
    live: Option<Live>,
    /// Bring the open file's tile into sight on the next frame.
    seek: bool,
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A tile being turned: which one, its view, and once read, its model's box and framing (the
/// model itself goes to `Gyro::tile_gpu`).
struct Live {
    index: usize,
    view: View,
    rx: Option<mpsc::Receiver<Result<(load::Mesh, Framed), String>>>,
    model: Option<Framed>,
}

/// A model's box for `matrices`, and how its picture frames it (`render::frame`): zoom, centre.
type Framed = (Shown, f32, [f32; 2]);

impl Folder {
    /// Reads tile `i`'s model on a worker thread, to turn it in place.
    fn turn(&mut self, ctx: &egui::Context, i: usize) {
        let (tx, rx) = mpsc::channel();
        let (path, ctx) = (self.files[i].clone(), ctx.clone());
        std::thread::spawn(move || {
            let read = load::load(&path).map(|m| {
                let (zoom, mid) = render::frame(&m);
                let s = Shown {
                    name: String::new(),
                    path,
                    tris: 0,
                    min: m.min,
                    max: m.max,
                    unit: m.unit,
                    z_up: m.z_up,
                    measure: String::new(),
                };
                (m, (s, zoom, mid))
            });
            let _ = tx.send(read);
            ctx.request_repaint();
        });
        self.live = Some(Live {
            index: i,
            view: HOME,
            rx: Some(rx),
            model: None,
        });
    }
}

struct Gyro {
    gpu: Arc<Mutex<Gpu>>,
    rx: Option<mpsc::Receiver<Loaded>>,
    shown: Option<Shown>,
    /// The file read last, shown or not, and its time when reading began: ←/→ go on from it,
    /// a newer time reads it again.
    file: Option<(PathBuf, Option<SystemTime>)>,
    error: String,
    view: View,
    /// No perspective (key 5); kept through view keys and other files.
    flat: bool,
    /// The floor grid (key G).
    grid: bool,
    /// The X, Y, Z sign in the corner (key A).
    axes: bool,
    /// Where the model was drawn last, for "Save picture…".
    view_rect: egui::Rect,
    /// A picture being saved: an error, or "" when it went well or the dialog was closed.
    saving: Option<mpsc::Receiver<String>>,
    /// Sharp and open edges as lines (key E).
    edges: bool,
    /// The section cut (key C), as a share of the model's height from its bottom; None when off.
    cut: Option<f32>,
    /// The folder view; kept while a model is shown, so F goes back to it without drawing again.
    folder: Option<Folder>,
    /// The folder view is on screen.
    browsing: bool,
    /// The read in `rx` began with the Open dialog, so its file leaves the folder view; other
    /// reads leave it when asked for (a slow read must not pull the user out of it later).
    dialog: bool,
    /// The model of the tile being turned.
    tile_gpu: Arc<Mutex<Gpu>>,
}

impl Gyro {
    fn new(cc: &eframe::CreationContext, file: Option<PathBuf>) -> Result<Self, String> {
        let gl = cc.gl.as_ref().ok_or("Gyro needs OpenGL")?;
        let mut app = Self {
            gpu: Arc::new(Mutex::new(Gpu::new(gl)?)),
            rx: None,
            shown: None,
            file: None,
            error: String::new(),
            view: HOME,
            flat: false,
            grid: true,
            axes: true,
            view_rect: egui::Rect::NOTHING,
            saving: None,
            edges: false,
            cut: None,
            folder: None,
            browsing: false,
            dialog: false,
            tile_gpu: Arc::new(Mutex::new(Gpu::new(gl)?)),
        };
        if let Some(f) = file {
            app.show_path(&cc.egui_ctx, f);
        }
        Ok(app)
    }

    /// A folder shows the folder view, a file its model.
    fn show_path(&mut self, ctx: &egui::Context, p: PathBuf) {
        if p.is_dir() {
            self.open_folder(ctx, std::path::absolute(&p).unwrap_or(p));
        } else {
            self.browsing = false;
            self.open(ctx, Some(p));
        }
    }

    /// Shows the folder view of `dir`: the tiles at once, their pictures one by one from a worker
    /// thread that reads one model at a time.
    fn open_folder(&mut self, ctx: &egui::Context, dir: PathBuf) {
        self.browsing = true;
        self.error.clear(); // an old model's message is not about this folder
        let name = dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} – Gyro")));
        if let Err(e) = std::fs::read_dir(&dir) {
            self.error = format!("{}: {e}", dir.display());
        }
        let files = folder_files(&dir);
        let times: Vec<_> = files.iter().map(|p| modified(p)).collect();
        if let Some(f) = &mut self.folder
            && f.dir == dir
            && f.files == files
            && f.times == times
        {
            f.seek = true; // shown before, the pictures are still there
            return;
        }
        // shortcut: the picture size is taken now, so a folder named on the command line of a
        // HiDPI screen gets pictures for a normal one; upgrade if they look soft there
        let px = (TILE * ctx.pixels_per_point()).round() as u32;
        let (tx, rx) = mpsc::channel();
        let (list, ctx) = (files.clone(), ctx.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        // shortcut: one worker, so pictures come one by one and a stuck SolidCraft or Blender run
        // holds up the rest until CONVERT_SECS; upgrade to a few workers if big folders feel slow
        std::thread::spawn(move || {
            for (i, f) in list.iter().enumerate() {
                if stopped.load(Ordering::Relaxed) {
                    return; // another folder took this one's place
                }
                let pic = picture(f, px).map(|img| {
                    let img = img.into_rgba8();
                    let size = [img.width() as usize, img.height() as usize];
                    egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw())
                });
                if tx.send((i, pic)).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        self.folder = Some(Folder {
            pics: vec![None; files.len()],
            dir,
            files,
            times,
            stop,
            rx,
            live: None,
            seek: true,
        });
    }

    /// Reads the file (or asks for one) on a worker thread, so big files and the dialog never freeze the window.
    fn open(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.dialog = path.is_none();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let path = path.or_else(|| {
                rfd::FileDialog::new()
                    .add_filter("3D files", &load::EXTS)
                    .add_filter("All files", &["*"])
                    .pick_file()
            });
            let msg = path.map(|p| {
                // absolute, so ←/→ also find the folder of a file named on the command line
                let p = std::path::absolute(&p).unwrap_or(p);
                // taken first, so a save during the read leaves a newer time and is read too
                let time = modified(&p);
                let read = load::load(&p).map(|mut m| {
                    let k = m.measure();
                    m.edges = m.edge_lines();
                    (m, k)
                });
                (p, time, read)
            });
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    /// Saves the view as it is on screen to a PNG, by default next to the model with its name.
    fn save_picture(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.saving = Some(rx);
        let (rect, ppp) = (self.view_rect, ctx.pixels_per_point());
        let model = self.shown.as_ref().map(|s| s.path.with_extension("png"));
        let ctx2 = ctx.clone();
        // the next frame's pixels, cut to the view; the dialog then runs on a thread, as in `open`
        ctx.request_screenshot(move |img| {
            let img = img.region(&rect, Some(ppp));
            std::thread::spawn(move || {
                let mut dialog = rfd::FileDialog::new().add_filter("PNG picture", &["png"]);
                if let Some(m) = &model
                    && let (Some(dir), Some(name)) = (m.parent(), m.file_name())
                {
                    dialog = dialog.set_directory(dir).set_file_name(name.to_string_lossy());
                }
                let msg = dialog.save_file().map_or(String::new(), |p| {
                    let (w, h) = (img.width() as u32, img.height() as u32);
                    let rgba = image::ExtendedColorType::Rgba8;
                    match image::save_buffer_with_format(&p, img.as_raw(), w, h, rgba, image::ImageFormat::Png) {
                        Ok(()) => String::new(),
                        Err(e) => format!("{}: {e}", p.display()),
                    }
                });
                let _ = tx.send(msg);
                ctx2.request_repaint();
            });
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        let Some(msg) = take(&mut self.rx) else {
            return;
        };
        let Some(msg) = msg else {
            self.error = "the file reader stopped without an answer".into();
            return;
        };
        let Some((path, time, read)) = msg else {
            self.error.clear(); // the dialog was closed
            return;
        };
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        match read {
            Ok((mut m, k)) => {
                // the same file read again keeps the view; another one starts from home
                if self.shown.as_ref().is_none_or(|s| s.path != path) {
                    self.view = HOME;
                }
                if self.dialog {
                    self.browsing = false;
                }
                if !self.browsing {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} – Gyro")));
                }
                self.shown = Some(Shown {
                    name,
                    path: path.clone(),
                    tris: m.idx.len() / 3,
                    min: m.min,
                    max: m.max,
                    unit: m.unit,
                    z_up: m.z_up,
                    measure: k.text(m.unit),
                });
                self.error = std::mem::take(&mut m.note);
                self.gpu.lock().unwrap().pending = Some(m);
            }
            // the model before stays on screen, so say which file failed
            Err(e) => self.error = format!("{name}: {e}"),
        }
        self.file = Some((path, time));
    }

    /// Takes in the folder view's new pictures, and the model of the tile being turned.
    fn receive_folder(&mut self, ctx: &egui::Context) {
        let Some(f) = &mut self.folder else {
            return;
        };
        for (i, pic) in f.rx.try_iter() {
            let name = f.files[i].to_string_lossy();
            f.pics[i] = Some(pic.map(|img| ctx.load_texture(name, img, egui::TextureOptions::LINEAR)));
        }
        if let Some(l) = &mut f.live
            && let Some(read) = take(&mut l.rx)
        {
            match read.unwrap_or_else(|| Err("the reader stopped without an answer".into())) {
                Ok((m, framed)) => {
                    self.tile_gpu.lock().unwrap().pending = Some(m);
                    l.model = Some(framed);
                }
                // the tile keeps its picture
                Err(e) => {
                    let name = f.files[l.index].file_name().unwrap_or_default().to_string_lossy();
                    self.error = format!("{name}: {e}");
                }
            }
        }
    }

    /// Key F: from the model to its folder's view, and back.
    fn flip_folder(&mut self, ctx: &egui::Context) {
        if !self.browsing {
            // with no file read yet (Gyro started on a folder), the folder shown before
            let dir = self.file.as_ref().and_then(|(f, _)| f.parent()).map(Path::to_path_buf);
            if let Some(dir) = dir.or_else(|| self.folder.as_ref().map(|f| f.dir.clone())) {
                self.open_folder(ctx, dir);
            }
        } else if let Some(s) = &self.shown {
            self.browsing = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{} – Gyro", s.name)));
        }
    }

    /// The folder view: the tiles in rows. Drag one to turn its model, double-click one to open it.
    fn folder_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(f) = &mut self.folder else {
            return;
        };
        let current = self.file.as_ref().map(|(p, _)| p.as_path());
        if f.files.is_empty() {
            ui.label("No 3D files in this folder.");
        }
        let mut open = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(14.0);
            ui.horizontal_wrapped(|ui| {
                for i in 0..f.files.len() {
                    let size = Vec2::new(TILE, TILE + 24.0); // the name under the picture
                    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
                    let pic = egui::Rect::from_min_size(rect.min, Vec2::splat(TILE));
                    gradient(ui.painter(), pic);
                    if resp.drag_started_by(PointerButton::Primary)
                        && f.live.as_ref().is_none_or(|l| l.index != i)
                    {
                        f.turn(ctx, i);
                    }
                    let (mut turned, mut busy) = (false, false);
                    if let Some(l) = f.live.as_mut().filter(|l| l.index == i) {
                        if resp.dragged_by(PointerButton::Primary) {
                            let d = resp.drag_delta();
                            l.view.yaw += d.x * 0.01;
                            l.view.pitch = (l.view.pitch + d.y * 0.01).clamp(-FRAC_PI_2, FRAC_PI_2);
                        }
                        busy = l.rx.is_some();
                        if let Some((s, zoom, mid)) = &l.model {
                            let (mv, proj) = matrices(&l.view, s, 1.0, PERSPECTIVE);
                            let proj = mul(&reframe(*zoom, *mid), &proj);
                            let look = Look {
                                flat: false,
                                grid: false,
                                edges: false,
                                plane: [0.0; 4],
                            };
                            let gpu = self.tile_gpu.clone();
                            let paint = egui_glow::CallbackFn::new(move |_, painter| {
                                gpu.lock().unwrap().paint(painter.gl(), &mv, &proj, look)
                            });
                            ui.painter().add(egui::PaintCallback {
                                rect: pic,
                                callback: Arc::new(paint),
                            });
                            turned = true;
                        }
                    }
                    let name = f.files[i].file_name().unwrap_or_default().to_string_lossy().into_owned();
                    resp = resp.on_hover_text(&name);
                    match &f.pics[i] {
                        _ if turned => {}
                        Some(Ok(tex)) => {
                            // fitted, keeping its shape: SolidCraft's saved pictures are wider than high
                            let res = tex.resolution_vec2();
                            let fit = res * (TILE / res.max_elem());
                            let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                            let at = egui::Rect::from_center_size(pic.center(), fit);
                            ui.painter().image(tex.id(), at, uv, Color32::WHITE);
                        }
                        Some(Err(e)) => {
                            let weak = ui.visuals().weak_text_color();
                            ui.painter().text(pic.center(), Align2::CENTER_CENTER, "no picture", FontId::proportional(13.0), weak);
                            resp = resp.on_hover_text(e);
                        }
                        None => busy = true,
                    }
                    if busy {
                        egui::Spinner::new().paint_at(ui, egui::Rect::from_center_size(pic.center(), Vec2::splat(24.0)));
                    }
                    let wrap = Some(egui::TextWrapMode::Truncate);
                    let galley = egui::WidgetText::from(name).into_galley(ui, wrap, TILE, egui::TextStyle::Body);
                    let at = egui::pos2(pic.center().x - galley.size().x / 2.0, pic.bottom() + 4.0);
                    ui.painter().galley(at, galley, ui.visuals().text_color());
                    // the file the model view has, and the tile under the pointer
                    let here = current == Some(f.files[i].as_path());
                    if here || resp.hovered() {
                        let v = ui.visuals();
                        let c = if here { v.selection.stroke.color } else { v.weak_text_color() };
                        ui.painter().rect_stroke(pic, 0.0, egui::Stroke::new(1.5, c), egui::StrokeKind::Outside);
                    }
                    if here && f.seek {
                        resp.scroll_to_me(Some(egui::Align::Center));
                    }
                    if resp.double_clicked() {
                        open = Some(f.files[i].clone());
                    }
                }
            });
        });
        f.seek = false;
        if let Some(p) = open {
            self.browsing = false;
            self.open(ctx, Some(p));
        }
    }
}

impl eframe::App for Gyro {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);
        if let Some(msg) = take(&mut self.saving) {
            let msg = msg.unwrap_or_else(|| "saving stopped without an answer".into());
            if !msg.is_empty() {
                self.error = msg;
            }
        }
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()))
        {
            self.show_path(&ctx, p);
        }
        self.receive_folder(&ctx);
        if ctx.input(|i| i.key_pressed(Key::F)) {
            self.flip_folder(&ctx);
        }
        // the model view's keys; with Ctrl or Alt held they are someone else's shortcut
        if !self.browsing && ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt) {
            // ←/→: the 3D file before or after this one in its folder. Not while one is loading: a held
            // key would start a read (maybe a SolidCraft or Blender run) for every file it passes.
            let step = ctx.input(|i| {
                i.key_pressed(Key::ArrowRight) as isize - i.key_pressed(Key::ArrowLeft) as isize
            });
            if step != 0
                && self.rx.is_none()
                && let Some(p) = self.file.as_ref().and_then(|(f, _)| neighbour(f, step))
            {
                self.open(&ctx, Some(p));
            }
            if let Some(&(_, yaw, pitch)) = VIEWS.iter().find(|v| ctx.input(|i| i.key_pressed(v.0))) {
                self.view = View { yaw, pitch, ..HOME };
            }
            if ctx.input(|i| i.key_pressed(Key::Num5)) {
                self.flat = !self.flat;
            }
            if ctx.input(|i| i.key_pressed(Key::G)) {
                self.grid = !self.grid;
            }
            if ctx.input(|i| i.key_pressed(Key::A)) {
                self.axes = !self.axes;
            }
            if ctx.input(|i| i.key_pressed(Key::E)) {
                self.edges = !self.edges;
            }
            if ctx.input(|i| i.key_pressed(Key::C)) {
                self.cut = self.cut.xor(Some(0.5));
            }
            if let Some(c) = &mut self.cut {
                let step = ctx.input(|i| {
                    i.key_pressed(Key::ArrowUp) as i32 - i.key_pressed(Key::ArrowDown) as i32
                });
                *c = (*c + step as f32 * 0.02).clamp(0.0, 1.0);
            }
        }
        // the file saved again (by SolidCraft, a slicer, Blender, ...): read it again
        // shortcut: only the file itself is watched, not its .mtl or .bin; upgrade if those change alone
        if self.rx.is_none()
            && let Some((f, t)) = &self.file
        {
            ctx.request_repaint_after(Duration::from_secs(1)); // so the time is looked at each second
            if modified(f).is_some_and(|m| Some(m) != *t) {
                let f = f.clone();
                self.open(&ctx, Some(f));
            }
        }

        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                // one dialog at a time: a second one's file would replace the first one's read
                if ui.add_enabled(!(self.dialog && self.rx.is_some()), egui::Button::new("Open…")).clicked() {
                    self.open(&ctx, None);
                }
                let can_save = self.shown.is_some() && self.saving.is_none() && !self.browsing;
                if ui.add_enabled(can_save, egui::Button::new("Save picture…")).clicked() {
                    self.save_picture(&ctx);
                }
                if self.browsing
                    && let Some(f) = &self.folder
                {
                    let name = f.dir.file_name().unwrap_or(f.dir.as_os_str()).to_string_lossy();
                    let n = f.files.len();
                    ui.label(format!("{name}   {n} 3D file{}", if n == 1 { "" } else { "s" }));
                } else if let Some(s) = &self.shown {
                    let z = [0, 1, 2].map(|a| s.max[a] - s.min[a]);
                    let grid = match self.grid {
                        true => format!("   grid {} {}", round_text(grid_step(s.min, s.max, s.z_up)), s.unit),
                        false => String::new(),
                    };
                    let cut = match self.cut {
                        Some(c) => format!("   cut at {} {:.2} {}", ["Y", "Z"][s.z_up as usize], -cut_plane(s, c)[3], s.unit),
                        None => String::new(),
                    };
                    ui.label(format!(
                        "{}   {} triangles   {:.2} × {:.2} × {:.2} {}   {}{grid}{cut}",
                        s.name, s.tris, z[0], z[1], z[2], s.unit, s.measure
                    ));
                }
                // a model being read, or pictures still being drawn in the folder view
                let drawing = self.browsing && self.folder.as_ref().is_some_and(|f| f.pics.iter().any(Option::is_none));
                if self.rx.is_some() || drawing {
                    ui.spinner();
                }
                // a tile that failed to turn says so while the other pictures are still drawn
                if self.rx.is_none() && !self.error.is_empty() {
                    let err = egui::RichText::new(&self.error).color(ui.visuals().error_fg_color);
                    ui.add(egui::Label::new(err).truncate()); // full text on hover
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let help = match (self.browsing, self.shown.is_some()) {
                        (true, true) => "drag a tile: turn it · double-click: open it · F: back to the model",
                        (true, false) => "drag a tile: turn it · double-click: open it",
                        (false, _) => "drag: turn · right-drag: move · scroll: zoom · double-click or 0: reset · 1 2 3: front, side, top · 5: flat view · G: grid · A: axes · E: edges · C: cut, ↑ ↓ move it · ← →: other files · F: folder",
                    };
                    // cut short (full text on hover) when the file's numbers need the room
                    ui.add(egui::Label::new(egui::RichText::new(help).weak()).truncate());
                });
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.browsing {
                self.folder_ui(ui, &ctx);
                return;
            }
            let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
            self.view_rect = rect;
            gradient(ui.painter(), rect);
            let Some(s) = &self.shown else {
                let hint = "Open a 3D file: STL, 3MF, OBJ, PLY, glTF, STEP, IGES, FBX, SolidCraft and more";
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    hint,
                    FontId::proportional(16.0),
                    ui.visuals().weak_text_color(),
                );
                return;
            };
            let aspect = rect.aspect_ratio();
            let (flat, axes) = (self.flat, self.axes);
            let look = Look {
                flat,
                grid: self.grid,
                edges: self.edges,
                plane: self.cut.map_or([0.0; 4], |c| cut_plane(s, c)),
            };
            let v = &mut self.view;
            let d = resp.drag_delta();
            if resp.dragged_by(PointerButton::Primary) {
                v.yaw += d.x * 0.01;
                v.pitch = (v.pitch + d.y * 0.01).clamp(-FRAC_PI_2, FRAC_PI_2);
            }
            if resp.dragged_by(PointerButton::Secondary) || resp.dragged_by(PointerButton::Middle) {
                // one pixel moves the model one pixel at its centre
                let k = 2.0 * v.dist / aspect.min(1.0) * (FOV / 2.0).tan() / rect.height();
                v.pan += Vec2::new(d.x, -d.y) * k;
            }
            if resp.hovered() {
                let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
                v.dist = (v.dist * (-scroll * 0.002).exp() / zoom).clamp(0.1, 50.0);
            }
            if resp.double_clicked() {
                *v = HOME;
            }
            let (mv, proj) = matrices(v, s, aspect, flat);
            if axes {
                let o = rect.left_bottom() + Vec2::new(40.0, -40.0);
                for (k, dir) in screen_axes(&mv) {
                    let c = [(230, 80, 80), (110, 200, 90), (90, 140, 240)][k];
                    let c = Color32::from_rgb(c.0, c.1, c.2);
                    ui.painter().line_segment([o, o + dir * 28.0], (2.0, c));
                    ui.painter().text(o + dir * 38.0, Align2::CENTER_CENTER, ["X", "Y", "Z"][k], FontId::proportional(12.0), c);
                }
            }
            let gpu = self.gpu.clone();
            let paint = egui_glow::CallbackFn::new(move |_, painter| {
                gpu.lock().unwrap().paint(painter.gl(), &mv, &proj, look)
            });
            ui.painter().add(egui::PaintCallback {
                rect,
                callback: Arc::new(paint),
            });
        });
    }
}

/// The floor grid's square: about a tenth of the model's footprint, rounded to 1, 2 or 5 times a
/// power of ten, in the file's units.
fn grid_step(min: [f32; 3], max: [f32; 3], z_up: bool) -> f32 {
    let (a, b) = if z_up { (0, 1) } else { (0, 2) };
    let span = (max[a] - min[a]).max(max[b] - min[b]);
    let want = if span > 0.0 { span / 10.0 } else { 0.1 };
    let base = 10f32.powf(want.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|k| k * base)
        .find(|&s| s >= want * 0.999) // 0.999: log10 rounding must not skip an exact 1, 2 or 5
        .unwrap_or(10.0 * base)
}

/// A grid square for the top bar: 0.05, not 0.049999997.
fn round_text(x: f32) -> String {
    let places = (-x.log10() - 1e-3).ceil().max(0.0) as usize; // 1e-3: 0.1 may log as -1.0000001
    format!("{x:.places$}")
}

/// The floor grid as line ends: squares of `grid_step` on the plane of the model's lowest point,
/// two squares past it on each side.
// shortcut: the floor is the model's lowest point, not the file's zero; upgrade if printer beds should show
fn grid(min: [f32; 3], max: [f32; 3], z_up: bool) -> Vec<[f32; 3]> {
    let (a, b, up) = if z_up { (0, 1, 2) } else { (0, 2, 1) };
    let step = grid_step(min, max, z_up);
    let lo = [a, b].map(|k| (min[k] / step).floor() as i64 - 2);
    let hi = [a, b].map(|k| (max[k] / step).ceil() as i64 + 2);
    // a hair under the model, so its bottom face hides the lines under it (also seen from inside,
    // through the section cut): far enough that the depth buffer keeps them apart
    let floor = min[up] - step * 2e-2;
    let at = |x: i64, y: i64| {
        let mut p = [floor; 3];
        (p[a], p[b]) = (x as f32 * step, y as f32 * step);
        p
    };
    let mut ends = Vec::new();
    for x in lo[0]..=hi[0] {
        ends.extend([at(x, lo[1]), at(x, hi[1])]);
    }
    for y in lo[1]..=hi[1] {
        ends.extend([at(lo[0], y), at(hi[0], y)]);
    }
    ends
}

/// Where the file's X, Y and Z point on screen (y down, as egui draws, length 1 when the axis lies
/// flat on the screen), farthest first so the nearest is drawn on top.
fn screen_axes(mv: &M4) -> [(usize, Vec2); 3] {
    let scale = (mv[0] * mv[0] + mv[1] * mv[1] + mv[2] * mv[2]).sqrt(); // mv scales evenly
    let mut a = [0, 1, 2].map(|k| (k, Vec2::new(mv[k * 4], -mv[k * 4 + 1]) / scale, mv[k * 4 + 2]));
    a.sort_by(|p, q| p.2.total_cmp(&q.2));
    a.map(|(k, d, _)| (k, d))
}

/// The section cut as a plane in file units: (normal, -height), positive above the cut, where the
/// model is not drawn. `share` is the height from the model's bottom, 0 to 1.
fn cut_plane(s: &Shown, share: f32) -> [f32; 4] {
    let up = if s.z_up { 2 } else { 1 };
    let mut p = [0.0; 4];
    p[up] = 1.0;
    p[3] = -(s.min[up] + share * (s.max[up] - s.min[up]));
    p
}

/// What a worker sent, if it has, and closes `rx`; `Some(None)` when the worker ended without
/// sending (it panicked), so the window does not wait for it forever.
fn take<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<Option<T>> {
    let got = match rx.as_ref()?.try_recv() {
        Ok(v) => Some(v),
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => None,
    };
    *rx = None;
    Some(got)
}

fn modified(p: &Path) -> Option<SystemTime> {
    // lint-allow(swallowed-error): a file that vanished or cannot be read has no time, and the
    // next read reports why
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// The viewer's background gradient (`BG`) over `rect`.
fn gradient(painter: &egui::Painter, rect: egui::Rect) {
    let [top, bottom] = BG.map(|[r, g, b]| Color32::from_rgb(r, g, b));
    let mut bg = egui::Mesh::default();
    for (p, c) in [
        (rect.left_top(), top),
        (rect.right_top(), top),
        (rect.right_bottom(), bottom),
        (rect.left_bottom(), bottom),
    ] {
        bg.colored_vertex(p, c);
    }
    bg.add_triangle(0, 1, 2);
    bg.add_triangle(0, 2, 3);
    painter.add(bg);
}

/// The 3D file `step` places after `path` in its folder (before it if negative), going round at
/// the ends.
fn neighbour(path: &Path, step: isize) -> Option<PathBuf> {
    let files = folder_files(path.parent()?);
    // a file that is gone (or hidden) still has neighbours: the ones around where it would sort
    let i = match files.binary_search_by_key(&name_key(path), |p| name_key(p)) {
        Ok(i) => i as isize + step,
        Err(i) => i as isize + step - (step > 0) as isize,
    };
    let n = files.len() as isize;
    (n > 0).then(|| files[i.rem_euclid(n) as usize].clone())
}

/// The 3D files in `dir`, in the order ← and → go through them. Hidden files are skipped, as in
/// Files.
// shortcut: case-blind name order, so part10 comes before part2 (Files sorts numbers by value);
// upgrade if that order gets in the way
fn folder_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            let ext = name
                .rsplit_once('.')
                .map_or("", |(_, e)| e)
                .to_ascii_lowercase();
            !name.starts_with('.') && load::EXTS.contains(&ext.as_str()) && p.is_file()
        })
        .collect();
    files.sort_by_cached_key(|p| name_key(p));
    files
}

/// Names compared case-blind; the exact name settles ties.
fn name_key(p: &Path) -> Option<(String, std::ffi::OsString)> {
    p.file_name()
        .map(|n| (n.to_string_lossy().to_lowercase(), n.to_owned()))
}

/// Zooms and moves what `proj` puts on screen, so a turned tile starts as its picture frames it
/// (`render::frame`).
fn reframe(zoom: f32, mid: [f32; 2]) -> M4 {
    let mut m = move_scale([0.0; 3], 1.0);
    (m[0], m[5], m[12], m[13]) = (zoom, zoom, -zoom * mid[0], -zoom * mid[1]);
    m
}

/// The `flat` argument of `matrices` for the normal view.
const PERSPECTIVE: bool = false;

/// Model-view and projection: fit the model in a unit sphere, stand it up, turn it, step back.
/// `flat` drops the perspective; the model's centre keeps its size on screen.
fn matrices(v: &View, s: &Shown, aspect: f32, flat: bool) -> (M4, M4) {
    let c = [0, 1, 2].map(|a| (s.min[a] + s.max[a]) / 2.0);
    let d = [0, 1, 2].map(|a| s.max[a] - s.min[a]);
    let r = d[0].hypot(d[1]).hypot(d[2]) / 2.0; // no overflow for huge models, as squares would
    let r = if r > 0.0 { r } else { 1.0 };
    let up = if s.z_up {
        rot_x(-FRAC_PI_2)
    } else {
        move_scale([0.0; 3], 1.0)
    };
    let d = v.dist / aspect.min(1.0); // tall windows need more distance to fit the width
    let parts = [
        move_scale([v.pan.x, v.pan.y, -d], 1.0),
        rot_x(v.pitch),
        rot_y(v.yaw),
        up,
        move_scale(c.map(|x| -x / r), 1.0 / r),
    ];
    let mv = parts.iter().skip(1).fold(parts[0], |acc, m| mul(&acc, m));
    let (f, near, far) = (1.0 / (FOV / 2.0).tan(), 0.01, 1000.0);
    if flat {
        let (h, near) = (d / f, -far); // half the height seen at the centre; nothing behind the eye is cut
        let z = 2.0 / (near - far);
        let proj = [
            1. / (h * aspect),
            0.,
            0.,
            0.,
            0.,
            1. / h,
            0.,
            0.,
            0.,
            0.,
            z,
            0.,
            0.,
            0.,
            (far + near) / (near - far),
            1.,
        ];
        return (mv, proj);
    }
    let proj = [
        f / aspect,
        0.,
        0.,
        0.,
        0.,
        f,
        0.,
        0.,
        0.,
        0.,
        (far + near) / (near - far),
        -1.,
        0.,
        0.,
        2. * far * near / (near - far),
        0.,
    ];
    (mv, proj)
}

fn mul(a: &M4, b: &M4) -> M4 {
    std::array::from_fn(|i| (0..4).map(|k| a[k * 4 + i % 4] * b[i / 4 * 4 + k]).sum())
}

fn move_scale(t: [f32; 3], s: f32) -> M4 {
    [
        s, 0., 0., 0., 0., s, 0., 0., 0., 0., s, 0., t[0], t[1], t[2], 1.,
    ]
}

fn rot_x(a: f32) -> M4 {
    let (s, c) = a.sin_cos();
    [1., 0., 0., 0., 0., c, s, 0., 0., -s, c, 0., 0., 0., 0., 1.]
}

fn rot_y(a: f32) -> M4 {
    let (s, c) = a.sin_cos();
    [c, 0., -s, 0., 0., 1., 0., 0., s, 0., c, 0., 0., 0., 0., 1.]
}

const VS: &str = "
in vec3 a_pos;
in vec4 a_col;
in vec3 a_nrm;
uniform mat4 u_mv;
uniform mat4 u_proj;
uniform vec4 u_plane; // the section cut in file units, 0 when off
out vec3 v_eye;
out vec3 v_nrm;
out vec4 v_col;
out float v_cut;
void main() {
    v_cut = dot(u_plane, vec4(a_pos, 1.0));
    vec4 e = u_mv * vec4(a_pos, 1.0);
    v_eye = e.xyz;
    v_nrm = mat3(u_mv) * a_nrm; // u_mv turns and scales evenly, so it carries normals too
    v_col = a_col;
    gl_Position = u_proj * e;
}";

// render::light in GLSL (keep the two in step). The face as drawn, turned toward the viewer, picks
// the side of the smooth normal we see, so inside-out and mirrored faces light right too.
const FS: &str = "
precision highp float;
in vec3 v_eye;
in vec3 v_nrm;
in vec4 v_col;
in float v_cut;
uniform float u_flat; // 1 in the flat view: the eye looks straight down -z everywhere
uniform vec4 u_plane;
out vec4 o_col;
void main() {
    if (v_cut > 0.0) discard; // above the section cut
    // shortcut: the inside is told by the faces' winding, so a file wound inside out shows its
    // outside in the cut colour; upgrade to a stencil cap if such files turn up
    if (u_plane != vec4(0.0) && !gl_FrontFacing) {
        o_col = vec4(0.85, 0.45, 0.25, 1.0); // the inside, seen through the cut
        return;
    }
    vec3 v = u_flat > 0.5 ? vec3(0.0, 0.0, 1.0) : normalize(-v_eye);
    vec3 f = cross(dFdx(v_eye), dFdy(v_eye));
    if (dot(f, v) < 0.0) f = -f;
    vec3 n = normalize(v_nrm);
    if (dot(n, f) < 0.0) n = -n;
    vec3 key = normalize(vec3(-0.5, 0.7, 0.55));
    vec3 fill = normalize(vec3(0.8, 0.1, 0.45));
    vec3 rim = normalize(vec3(0.2, 0.45, -0.9));
    vec3 lit = mix(vec3(0.10, 0.10, 0.11), vec3(0.24, 0.26, 0.30), 0.5 + 0.5 * n.y)
        + vec3(1.0, 0.96, 0.9) * max(dot(n, key), 0.0)
        + vec3(0.30, 0.34, 0.40) * max(dot(n, fill), 0.0)
        + 0.25 * max(dot(n, rim), 0.0);
    float spec = 0.25 * pow(max(dot(n, normalize(key + v)), 0.0), 40.0);
    float edge = 0.08 * pow(1.0 - max(dot(n, v), 0.0), 3.0);
    vec3 c = pow(v_col.rgb, vec3(2.2)) * lit + spec + edge;
    o_col = vec4(min(pow(max(c, 0.0), vec3(1.0 / 2.2)), 1.0), 1.0);
}";

// the floor grid and the edge lines
const LINE_VS: &str = "
in vec3 a_pos;
uniform mat4 u_mv;
uniform mat4 u_proj;
uniform vec4 u_plane;
out float v_cut;
void main() {
    v_cut = dot(u_plane, vec4(a_pos, 1.0));
    gl_Position = u_proj * u_mv * vec4(a_pos, 1.0);
}";

const LINE_FS: &str = "
precision highp float;
in float v_cut;
uniform vec4 u_col;
out vec4 o_col;
void main() {
    if (v_cut > 0.0) discard; // above the section cut
    o_col = u_col;
}";

/// What to draw besides the model, for `Gpu::paint`.
#[derive(Clone, Copy)]
struct Look {
    flat: bool,
    grid: bool,
    edges: bool,
    /// The section cut (`cut_plane`), 0 when off.
    plane: [f32; 4],
}

/// GPU side: the model's shader and mesh, and the lines' shader with the floor grid and the edges.
struct Gpu {
    prog: glow::Program,
    vao: glow::VertexArray,
    bufs: [glow::Buffer; 4],
    count: i32,
    line_prog: glow::Program,
    grid_vao: glow::VertexArray,
    grid_buf: glow::Buffer,
    grid_count: i32,
    edge_vao: glow::VertexArray,
    edge_buf: glow::Buffer,
    edge_count: i32,
    /// Uploaded on the next paint, where the GL context is current.
    pending: Option<load::Mesh>,
}

impl Gpu {
    fn new(gl: &glow::Context) -> Result<Self, String> {
        let ver = egui_glow::ShaderVersion::get(gl);
        if !ver.is_new_shader_interface() {
            return Err("Gyro needs OpenGL 3 or newer".into());
        }
        let program = |vs: &str, fs: &str, attrs: &[&str]| unsafe {
            let prog = gl.create_program()?;
            for (kind, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
                let sh = gl.create_shader(kind)?;
                gl.shader_source(sh, &format!("{}\n{src}", ver.version_declaration()));
                gl.compile_shader(sh);
                if !gl.get_shader_compile_status(sh) {
                    return Err(gl.get_shader_info_log(sh));
                }
                gl.attach_shader(prog, sh);
                gl.delete_shader(sh);
            }
            for (i, a) in attrs.iter().enumerate() {
                gl.bind_attrib_location(prog, i as u32, a);
            }
            gl.link_program(prog);
            if !gl.get_program_link_status(prog) {
                return Err(gl.get_program_info_log(prog));
            }
            Ok(prog)
        };
        let prog = program(VS, FS, &["a_pos", "a_col", "a_nrm"])?;
        let line_prog = program(LINE_VS, LINE_FS, &["a_pos"])?;
        unsafe {
            let bufs = [
                gl.create_buffer()?,
                gl.create_buffer()?,
                gl.create_buffer()?,
                gl.create_buffer()?,
            ];
            Ok(Self {
                prog,
                vao: gl.create_vertex_array()?,
                bufs,
                count: 0,
                line_prog,
                grid_vao: gl.create_vertex_array()?,
                grid_buf: gl.create_buffer()?,
                grid_count: 0,
                edge_vao: gl.create_vertex_array()?,
                edge_buf: gl.create_buffer()?,
                edge_count: 0,
                pending: None,
            })
        }
    }

    fn paint(&mut self, gl: &glow::Context, mv: &M4, proj: &M4, look: Look) {
        let lines = |vao, buf, ends: &[[f32; 3]]| unsafe {
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(buf));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck::cast_slice(ends), glow::STATIC_DRAW);
            gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 0, 0);
            gl.enable_vertex_attrib_array(0);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            ends.len() as i32
        };
        unsafe {
            if let Some(m) = self.pending.take() {
                gl.bind_vertex_array(Some(self.vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.bufs[0]));
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    bytemuck::cast_slice(&m.pos),
                    glow::STATIC_DRAW,
                );
                gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 0, 0);
                gl.enable_vertex_attrib_array(0);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.bufs[1]));
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    bytemuck::cast_slice(&m.col),
                    glow::STATIC_DRAW,
                );
                gl.vertex_attrib_pointer_f32(1, 4, glow::UNSIGNED_BYTE, true, 0, 0);
                gl.enable_vertex_attrib_array(1);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.bufs[3]));
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    bytemuck::cast_slice(&m.nrm),
                    glow::STATIC_DRAW,
                );
                gl.vertex_attrib_pointer_f32(2, 3, glow::BYTE, true, 4, 0);
                gl.enable_vertex_attrib_array(2);
                gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.bufs[2]));
                gl.buffer_data_u8_slice(
                    glow::ELEMENT_ARRAY_BUFFER,
                    bytemuck::cast_slice(&m.idx),
                    glow::STATIC_DRAW,
                );
                gl.bind_vertex_array(None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                self.count = m.idx.len() as i32;
                self.grid_count = lines(self.grid_vao, self.grid_buf, &self::grid(m.min, m.max, m.z_up));
                self.edge_count = lines(self.edge_vao, self.edge_buf, &m.edges);
            }
            if self.count == 0 {
                return;
            }
            // egui draws no depth, so the whole depth buffer is ours; egui turns the depth test off again after us
            gl.enable(glow::DEPTH_TEST);
            gl.clear(glow::DEPTH_BUFFER_BIT);
            gl.use_program(Some(self.prog));
            gl.uniform_matrix_4_f32_slice(
                gl.get_uniform_location(self.prog, "u_mv").as_ref(),
                false,
                mv,
            );
            gl.uniform_matrix_4_f32_slice(
                gl.get_uniform_location(self.prog, "u_proj").as_ref(),
                false,
                proj,
            );
            gl.uniform_1_f32(
                gl.get_uniform_location(self.prog, "u_flat").as_ref(),
                look.flat as i32 as f32,
            );
            gl.uniform_4_f32_slice(gl.get_uniform_location(self.prog, "u_plane").as_ref(), &look.plane);
            if look.edges {
                // the faces a hair back, so the edge lines on them win the depth test
                gl.enable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(1.0, 1.0);
            }
            gl.bind_vertex_array(Some(self.vao));
            gl.draw_elements(glow::TRIANGLES, self.count, glow::UNSIGNED_INT, 0);
            gl.disable(glow::POLYGON_OFFSET_FILL);
            // lines after the model, see-through, and hidden where the model is in front
            gl.use_program(Some(self.line_prog));
            for (name, m) in [("u_mv", mv), ("u_proj", proj)] {
                gl.uniform_matrix_4_f32_slice(
                    gl.get_uniform_location(self.line_prog, name).as_ref(),
                    false,
                    m,
                );
            }
            gl.uniform_4_f32_slice(gl.get_uniform_location(self.line_prog, "u_plane").as_ref(), &look.plane);
            let col = gl.get_uniform_location(self.line_prog, "u_col");
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.depth_mask(false);
            if look.edges {
                gl.uniform_4_f32_slice(col.as_ref(), &[0.06, 0.06, 0.07, 0.8]);
                gl.bind_vertex_array(Some(self.edge_vao));
                gl.draw_arrays(glow::LINES, 0, self.edge_count);
            }
            if look.grid {
                if look.edges {
                    // the grid sits a hair under the model, so it needs the faces' true depth back:
                    // a depth-only redraw without the offset (always nearer, so no clear needed)
                    gl.use_program(Some(self.prog));
                    gl.color_mask(false, false, false, false);
                    gl.depth_mask(true);
                    gl.bind_vertex_array(Some(self.vao));
                    gl.draw_elements(glow::TRIANGLES, self.count, glow::UNSIGNED_INT, 0);
                    gl.color_mask(true, true, true, true);
                    gl.depth_mask(false);
                    gl.use_program(Some(self.line_prog));
                }
                gl.uniform_4_f32_slice(col.as_ref(), &[1.0, 1.0, 1.0, 0.16]);
                gl.bind_vertex_array(Some(self.grid_vao));
                gl.draw_arrays(glow::LINES, 0, self.grid_count);
            }
            gl.depth_mask(true);
            gl.bind_vertex_array(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdrop_covers_the_clear_part_and_keeps_the_model() {
        let red = image::Rgba([200, 30, 30, 255]);
        let mut img = image::RgbaImage::new(4, 4);
        img.put_pixel(1, 1, red);
        img.put_pixel(2, 2, image::Rgba([200, 30, 30, 128]));
        let out = backdrop(img);
        assert_eq!(out.get_pixel(1, 1), &red, "the model stays as drawn");
        assert_eq!(out.get_pixel(0, 0)[3], 140, "55% over the file manager's checkerboard");
        assert!(out.get_pixel(0, 0)[2] > out.get_pixel(0, 3)[2] + 20, "lighter at the top");
        let edge = out.get_pixel(2, 2);
        assert!(edge[3] > 128 && edge[3] < 255 && edge[0] > 140, "{edge:?}");
    }

    #[test]
    fn arrows_go_through_the_folders_3d_files_by_name() {
        // lint-allow(fixed-temp-path): the process id makes it one folder per run; the test removes it
        let dir = std::env::temp_dir().join(format!("gyro-test-next-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("e.stl")).unwrap(); // a folder, not a file
        for f in ["a.stl", "B.obj", "d.STL", ".hidden.stl", "notes.txt"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let next = |f: &str, step| {
            neighbour(&dir.join(f), step)
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        };
        assert_eq!(next("a.stl", 1).as_deref(), Some("B.obj"), "case-blind");
        assert_eq!(next("B.obj", 1).as_deref(), Some("d.STL"));
        assert_eq!(
            next("d.STL", 1).as_deref(),
            Some("a.stl"),
            "round at the end, past the .txt and the folder named e.stl"
        );
        assert_eq!(
            next("a.stl", -1).as_deref(),
            Some("d.STL"),
            "round at the start, past the hidden file"
        );
        assert_eq!(
            next("c.stl", 1).as_deref(),
            Some("d.STL"),
            "a file that is gone still has neighbours"
        );
        assert_eq!(next("c.stl", -1).as_deref(), Some("B.obj"));
        let tiles: Vec<_> = folder_files(&dir)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(tiles, ["a.stl", "B.obj", "d.STL"], "the folder view, in the same order");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_turned_tile_starts_as_its_picture_frames_it() {
        // a long, low box: pictures fit what is drawn, not the bounding sphere, so the tile must too
        let mut m = load::Mesh {
            max: [100.0, 10.0, 4.0],
            z_up: true,
            ..Default::default()
        };
        m.pos = (0..8)
            .map(|i| [0, 1, 2].map(|a| if i >> a & 1 == 1 { m.max[a] } else { 0.0 }))
            .collect();
        let (zoom, mid) = render::frame(&m);
        let s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: m.min,
            max: m.max,
            unit: "",
            z_up: true,
            measure: String::new(),
        };
        let (mv, proj) = matrices(&HOME, &s, 1.0, false);
        let all = mul(&mul(&reframe(zoom, mid), &proj), &mv);
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        for p in &m.pos {
            let c: [f32; 4] =
                std::array::from_fn(|r| all[r] * p[0] + all[4 + r] * p[1] + all[8 + r] * p[2] + all[12 + r]);
            for k in 0..2 {
                (lo[k], hi[k]) = (lo[k].min(c[k] / c[3]), hi[k].max(c[k] / c[3]));
            }
        }
        let span = (hi[0] - lo[0]).max(hi[1] - lo[1]);
        assert!((span - 2.0 * (1.0 - 2.0 * render::MARGIN)).abs() < 1e-4, "fills it but the margins: {span}");
        assert!((lo[0] + hi[0]).abs() < 1e-4 && (lo[1] + hi[1]).abs() < 1e-4, "centred: {lo:?} {hi:?}");
    }

    #[test]
    fn home_view_fits_the_model_and_keeps_z_up() {
        let s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: [0.0; 3],
            max: [2.0, 4.0, 6.0],
            unit: "mm",
            z_up: true,
            measure: String::new(),
        };
        let (mv, proj) = matrices(&HOME, &s, 1.5, false);
        let c = mul(&proj, &mv);
        let ndc = |p: [f32; 3]| {
            let v: [f32; 4] = std::array::from_fn(|r| {
                c[r] * p[0] + c[4 + r] * p[1] + c[8 + r] * p[2] + c[12 + r]
            });
            [v[0] / v[3], v[1] / v[3], v[2] / v[3]]
        };
        let mid = ndc([1.0, 2.0, 3.0]);
        assert!(
            mid[0].abs() < 1e-5 && mid[1].abs() < 1e-5,
            "centre lands mid-screen: {mid:?}"
        );
        for x in [0.0, 2.0] {
            for y in [0.0, 4.0] {
                for z in [0.0, 6.0] {
                    assert!(
                        ndc([x, y, z]).iter().all(|c| c.abs() < 1.0),
                        "corner {x},{y},{z} off screen"
                    );
                }
            }
        }
        assert!(ndc([1.0, 2.0, 6.0])[1] > 0.0, "+Z shows as up");
    }

    #[test]
    fn number_keys_show_front_side_and_top() {
        // a Z-up model 10 deep: which side is nearest the camera in each view
        let s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: [-1.0; 3],
            max: [1.0; 3],
            unit: "mm",
            z_up: true,
            measure: String::new(),
        };
        let eye_z = |k: Key, p: [f32; 3]| {
            let &(_, yaw, pitch) = VIEWS.iter().find(|v| v.0 == k).unwrap();
            let (mv, _) = matrices(&View { yaw, pitch, ..HOME }, &s, 1.0, false);
            mv[2] * p[0] + mv[6] * p[1] + mv[10] * p[2] + mv[14]
        };
        let nearest = |k| {
            let sides = [[0., -1., 0.], [1., 0., 0.], [0., 0., 1.], [0., 1., 0.], [-1., 0., 0.], [0., 0., -1.]];
            sides.into_iter().max_by(|a, b| eye_z(k, *a).total_cmp(&eye_z(k, *b))).unwrap()
        };
        assert_eq!(nearest(Key::Num1), [0., -1., 0.], "front = the -Y side of a Z-up model");
        assert_eq!(nearest(Key::Num2), [1., 0., 0.], "right side = +X");
        assert_eq!(nearest(Key::Num3), [0., 0., 1.], "top = +Z");
    }

    #[test]
    fn axes_point_where_the_view_shows_them() {
        let s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: [-1.0; 3],
            max: [1.0; 3],
            unit: "mm",
            z_up: true,
            measure: String::new(),
        };
        let front = View { yaw: 0.0, pitch: 0.0, ..HOME };
        let a = screen_axes(&matrices(&front, &s, 1.0, false).0);
        let dir = |k| a.iter().find(|p| p.0 == k).unwrap().1;
        assert!((dir(0) - Vec2::new(1.0, 0.0)).length() < 1e-5, "front: X to the right");
        assert!((dir(2) - Vec2::new(0.0, -1.0)).length() < 1e-5, "front: Z up (egui y is down)");
        assert!(dir(1).length() < 1e-5, "front: Y points into the screen");
        assert_eq!(a[0].0, 1, "Y points away, so it is drawn first, under the others");
        let home = screen_axes(&matrices(&HOME, &s, 1.0, false).0);
        assert!(home.iter().all(|p| p.1.length() > 0.2), "the start view shows all three");
    }

    #[test]
    fn section_cut_lies_level_at_its_share_of_the_height() {
        let mut s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: [0.0, 0.0, 10.0],
            max: [1.0, 1.0, 30.0],
            unit: "mm",
            z_up: true,
            measure: String::new(),
        };
        let side = |p: [f32; 4], q: [f32; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2] + p[3];
        let p = cut_plane(&s, 0.25);
        assert_eq!(p, [0.0, 0.0, 1.0, -15.0], "a quarter up from the bottom, along Z");
        assert!(side(p, [0.5, 0.5, 16.0]) > 0.0 && side(p, [0.5, 0.5, 14.0]) < 0.0, "the top goes");
        s.z_up = false;
        assert_eq!(cut_plane(&s, 1.0), [0.0, 1.0, 0.0, -1.0], "Y-up files cut along Y; 1 cuts nothing off");
    }

    #[test]
    fn grid_squares_are_round_numbers_under_the_model() {
        let step = |w: f32| grid_step([0.0; 3], [w, w / 2.0, 7.0], true);
        assert_eq!(step(20.0), 2.0);
        assert_eq!(step(150.0), 20.0);
        assert_eq!(step(10.0), 1.0, "an exact 1 stays 1");
        assert!((step(0.3) - 0.05).abs() < 1e-6);
        assert_eq!(step(0.0), 0.1, "a flat point still gets a grid");
        let texts = [0.3, 0.003, 1.0, 0.01, 20.0, 1e4].map(|w| round_text(step(w)));
        assert_eq!(texts, ["0.05", "0.0005", "0.1", "0.001", "2", "1000"]);
        let (min, max) = ([3.0, -1.0, 2.0], [9.0, 4.0, 5.0]);
        let ends = grid(min, max, true);
        assert!(ends.iter().all(|p| p[2] < 2.0 && p[2] > 1.97), "on the floor, just under the model");
        let lo = ends.iter().fold([f32::MAX; 2], |m, p| [m[0].min(p[0]), m[1].min(p[1])]);
        let hi = ends.iter().fold([f32::MIN; 2], |m, p| [m[0].max(p[0]), m[1].max(p[1])]);
        assert!(lo[0] < 3.0 && lo[1] < -1.0 && hi[0] > 9.0 && hi[1] > 4.0, "past the footprint");
        let y_up = grid([0.0; 3], [1.0, 3.0, 1.0], false);
        assert!(y_up.iter().all(|p| p[1] < 0.0 && p[1] > -0.03), "Y-up files: floor is the lowest Y");
    }

    #[test]
    fn flat_view_keeps_the_centre_size_and_drops_perspective() {
        let s = Shown {
            name: String::new(),
            path: PathBuf::new(),
            tris: 0,
            min: [-1.0; 3],
            max: [1.0; 3],
            unit: "mm",
            z_up: true,
            measure: String::new(),
        };
        let front = View { yaw: 0.0, pitch: 0.0, ..HOME };
        let x = |flat, p: [f32; 3]| {
            let (mv, proj) = matrices(&front, &s, 1.5, flat);
            let c = mul(&proj, &mv);
            let v: [f32; 4] = std::array::from_fn(|r| {
                c[r] * p[0] + c[4 + r] * p[1] + c[8 + r] * p[2] + c[12 + r]
            });
            v[0] / v[3]
        };
        // the model's front and back corners (-Y is nearest in the front view)
        let (near, back) = ([1.0, -1.0, 0.0], [1.0, 1.0, 0.0]);
        assert!(x(false, near) > x(false, back) + 0.01, "perspective: nearer looks wider");
        assert!((x(true, near) - x(true, back)).abs() < 1e-5, "flat: depth changes nothing");
        let mid = [1.0, 0.0, 0.0];
        assert!((x(true, mid) - x(false, mid)).abs() < 1e-5, "same size at the centre");
    }

    #[test]
    fn a_worker_that_ends_without_sending_is_not_waited_for() {
        let (tx, rx) = mpsc::channel::<u8>();
        let mut rx = Some(rx);
        assert_eq!(take(&mut rx), None, "still working");
        tx.send(7).unwrap();
        assert_eq!(take(&mut rx), Some(Some(7)));
        assert!(rx.is_none(), "one answer per read");
        let (tx, rx) = mpsc::channel::<u8>();
        let mut rx = Some(rx);
        drop(tx); // the worker panicked
        assert_eq!(take(&mut rx), Some(None));
        assert!(rx.is_none());
    }

    #[test]
    fn the_shader_and_the_thumbnails_light_alike() {
        // FS and render::light are written twice; a light retuned in one makes tiles jump when turned
        // without render.rs's own tests, which call light() with the key light too
        let cpu = include_str!("render.rs").split("#[cfg(test)]").next().unwrap();
        for lit in [
            "-0.5, 0.7, 0.55",
            "0.8, 0.1, 0.45",
            "0.2, 0.45, -0.9",
            "0.10, 0.10, 0.11",
            "0.24, 0.26, 0.30",
            "1.0, 0.96, 0.9",
            "0.30, 0.34, 0.40",
        ] {
            assert!(FS.contains(lit) && cpu.contains(lit), "{lit} is not in both lights");
        }
    }
}
