// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-only

//! File readers: every format becomes one triangle mesh.

use quick_xml::events::{BytesStart, Event};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{fs, path};

/// Extensions Gyro opens. The ones in `CAD` go through SolidCraft, the ones in `BLENDER` through Blender.
pub const EXTS: [&str; 29] = [
    "stl", "3mf", "obj", "ply", "glb", "gltf", "off", "amf", "3ds", "dae", "wrl", "x3d", "step", "stp", "iges",
    "igs", "3dm", "fcstd", "usd", "usda", "usdc", "usdz", "sc", "scprt", "scasm", "solidcraft", "fbx", "blend",
    "abc",
];
const CAD: [&str; 14] = [
    "step", "stp", "iges", "igs", "3dm", "fcstd", "usd", "usda", "usdc", "usdz", "sc", "scprt", "scasm",
    "solidcraft",
];
const BLENDER: [&str; 3] = ["fbx", "blend", "abc"];
const GREY: [u8; 4] = [185, 190, 200, 255];
/// Identity in the row-vector affine form 3MF uses: p' = p·L + t, L in [0..9], t in [9..12].
const ID: [f32; 12] = [1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0.];
const DRACO: &str = "this glTF is packed with Draco";
/// Nodes a scene may visit: a node listed as its own child must end, not loop for ever.
const NODES: u32 = 1_000_000;
/// How deep scene nodes may nest: a node that is its own child would overflow the stack long
/// before NODES runs out, and that aborts the process, which catch_unwind cannot stop.
const DEPTH: u32 = 256;
/// Points a model may have: parts placed many times over can multiply a small file past memory.
const POINTS: usize = 50_000_000;

/// Errs once the model has more than POINTS points; called after each part is added.
fn room(m: &Mesh) -> Result<(), String> {
    if m.pos.len() > POINTS {
        return Err(format!("the model has more than {} million points", POINTS / 1_000_000));
    }
    Ok(())
}
/// Seconds a converter may run before it is stopped; 0 = no limit. Set once at start: the app 600,
/// the thumbnailer 120; --check leaves it at 0.
pub static CONVERT_SECS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct Mesh {
    pub pos: Vec<[f32; 3]>,
    /// One per vertex; `finish` fills GREY when the file has none.
    pub col: Vec<[u8; 4]>,
    /// One per vertex, unit length times 127; `finish` works them out when the file has none.
    pub nrm: Vec<[i8; 4]>,
    pub idx: Vec<u32>,
    pub z_up: bool,
    /// "" when the format does not say.
    pub unit: &'static str,
    pub min: [f32; 3],
    pub max: [f32; 3],
    /// Shown beside the file name: what the file holds that Gyro could not show.
    pub note: String,
    /// Line ends of the sharp and open edges (`edge_lines`); the viewer fills it, thumbnails don't.
    pub edges: Vec<[f32; 3]>,
}

impl Mesh {
    /// A mesh whose file stands it up along +Z (CAD and printing formats).
    fn up_z(unit: &'static str) -> Self {
        Self {
            z_up: true,
            unit,
            ..Default::default()
        }
    }

    /// A mesh whose file stands it up along +Y (glTF, OBJ and other scene formats).
    fn up_y(unit: &'static str) -> Self {
        Self {
            unit,
            ..Default::default()
        }
    }

    pub fn size(&self) -> [f32; 3] {
        [0, 1, 2].map(|a| self.max[a] - self.min[a])
    }

    /// Volume, surface area and holes, in the file's units. Corners are matched by position, as
    /// many files repeat a corner for each triangle.
    // shortcut: an edge shared by 3+ triangles counts as closed, and a model that cuts through
    // itself gets a wrong volume; upgrade if printers' checks need those
    pub fn measure(&self) -> Measure {
        let weld = self.weld();
        let (mut volume, mut area) = (0.0f64, 0.0f64);
        let mut edges = Vec::with_capacity(self.idx.len());
        for t in self.idx.as_chunks::<3>().0 {
            let [a, b, c] = t.map(|i| self.pos[i as usize].map(f64::from));
            let x = |u: [f64; 3], v: [f64; 3]| {
                [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]]
            };
            let bc = x(b, c);
            volume += (a[0] * bc[0] + a[1] * bc[1] + a[2] * bc[2]) / 6.0;
            let n = x([0, 1, 2].map(|k| b[k] - a[k]), [0, 1, 2].map(|k| c[k] - a[k]));
            area += (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt() / 2.0;
            let w = t.map(|i| weld[i as usize] as u64);
            for (p, q) in [(w[0], w[1]), (w[1], w[2]), (w[2], w[0])] {
                if p != q {
                    edges.push(p.min(q) << 32 | p.max(q));
                }
            }
        }
        edges.sort_unstable();
        let open_edges = edges.chunk_by(|a, b| a == b).filter(|e| e.len() == 1).count();
        Measure {
            volume: volume.abs(), // a model turned inside out comes out negative
            area,
            open_edges,
        }
    }

    /// One number per vertex, the same for vertices at the same point.
    fn weld(&self) -> Vec<u32> {
        let mut ids = HashMap::with_capacity(self.pos.len());
        (self.pos.iter())
            .map(|p| {
                let n = ids.len() as u32;
                *ids.entry(p.map(f32::to_bits)).or_insert(n)
            })
            .collect()
    }

    /// Line ends for the edges worth drawing: where two faces meet at more than 30°, the rims of
    /// holes (one face) and edges three or more faces share. Corners are matched by position.
    pub fn edge_lines(&self) -> Vec<[f32; 3]> {
        const SHARP: f32 = 0.866; // cos 30°
        let weld = self.weld();
        let tris = self.idx.as_chunks::<3>().0;
        let normal = |t: &[u32; 3]| {
            let [a, b, c] = t.map(|i| self.pos[i as usize]);
            let n = cross(sub(b, a), sub(c, a));
            let l = len(n);
            n.map(|x| x / l) // NaN for a triangle with no area: never counts as sharp
        };
        // (edge, triangle, its two vertices) for every triangle side
        let mut sides = Vec::with_capacity(self.idx.len());
        for (k, t) in tris.iter().enumerate() {
            for (i, j) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                let (p, q) = (weld[i as usize] as u64, weld[j as usize] as u64);
                if p != q {
                    sides.push((p.min(q) << 32 | p.max(q), k as u32, i, j));
                }
            }
        }
        sides.sort_unstable_by_key(|s| s.0);
        let mut ends = Vec::new();
        for e in sides.chunk_by(|a, b| a.0 == b.0) {
            let draw = match e {
                [a, b] => {
                    let (n, m) = (normal(&tris[a.1 as usize]), normal(&tris[b.1 as usize]));
                    // the sign drops out, so a neighbour wound the other way is no edge
                    (n[0] * m[0] + n[1] * m[1] + n[2] * m[2]).abs() < SHARP
                }
                _ => true,
            };
            if draw {
                ends.extend([self.pos[e[0].2 as usize], self.pos[e[0].3 as usize]]);
            }
        }
        ends
    }
}

pub struct Measure {
    /// Only right when `open_edges` is 0.
    pub volume: f64,
    pub area: f64,
    /// Edges only one triangle has: the rims of holes.
    pub open_edges: usize,
}

impl Measure {
    pub fn text(&self, unit: &str) -> String {
        let (sq, cube) = if unit.is_empty() {
            (String::new(), String::new())
        } else {
            (format!(" {unit}²"), format!(" {unit}³"))
        };
        let area = format!("area {:.2}{sq}", self.area);
        match self.open_edges {
            0 => format!("volume {:.2}{cube}   {area}", self.volume),
            n => format!("not closed: {n} open edges   {area}"),
        }
    }
}

pub fn load(path: &Path) -> Result<Mesh, String> {
    // a reader bug or a file that trips the gltf crate must not take the app down
    std::panic::catch_unwind(|| read_any(path))
        .unwrap_or_else(|_| Err("Gyro could not read this file (the reader crashed)".into()))
}

fn read_any(path: &Path) -> Result<Mesh, String> {
    // not Path::extension: that sees no extension in names like ".3mf" (Bambu autosaves)
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let ext = name
        .rsplit_once('.')
        .map_or("", |(_, e)| e)
        .to_ascii_lowercase();
    let dir = path.parent().unwrap_or(Path::new("."));
    // a reader missing from EXTS would open here but not in the folder view or the Open dialog
    let known = if EXTS.contains(&ext.as_str()) { ext.as_str() } else { "" };
    let mesh = match known {
        "stl" => stl(&read(path)?),
        "obj" => obj(&text(path)?, dir),
        "ply" => ply(&read(path)?),
        // Gyro has no Draco decoder; Blender has one
        "glb" | "gltf" => match gltf(&read(path)?, dir) {
            Err(e) if e == DRACO => blender(path).map_err(|b| format!("{e}, and Blender could not unpack it: {b}")),
            m => m,
        },
        "3mf" => three_mf(fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?, Some(dir)),
        "off" => off(&text(path)?),
        "amf" => amf(&read(path)?),
        "3ds" => three_ds(&read(path)?),
        "dae" => dae(&text(path)?),
        "wrl" => vrml(&text(path)?),
        "x3d" => x3d(&text(path)?),
        e if CAD.contains(&e) => cad(path),
        e if BLENDER.contains(&e) => blender(path),
        _ => Err(format!("Gyro does not know .{ext} files")),
    }?;
    finish(mesh)
}

/// A text file without the byte order mark some Windows tools write first.
fn text(p: &Path) -> Result<String, String> {
    let s = String::from_utf8_lossy(&read(p)?).into_owned();
    Ok(s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s))
}

/// A regular file's bytes: a file a model names (mtllib, a glTF buffer) may be /dev/zero or a FIFO.
fn read(p: &Path) -> Result<Vec<u8>, String> {
    let bytes = || match fs::metadata(p)?.is_file() {
        true => fs::read(p),
        false => Err(std::io::Error::other("not a file")),
    };
    bytes().map_err(|e| format!("{}: {e}", p.display()))
}

/// Checks what the GPU will read (file data decides the indices), adds normals, works out the bounds.
fn finish(mut m: Mesh) -> Result<Mesh, String> {
    m.idx.truncate(m.idx.len() / 3 * 3);
    if m.idx.is_empty() {
        return Err("no triangles in this file".into());
    }
    let n = m.pos.len();
    if let Some(i) = m.idx.iter().find(|&&i| i as usize >= n) {
        return Err(format!(
            "broken file: a triangle uses vertex {i}, but there are only {n}"
        ));
    }
    // one inf or NaN point would make the whole model's frame NaN, so nothing at all is drawn
    if m.pos.iter().flatten().any(|v| !v.is_finite()) {
        return Err("broken file: a point is not a finite number".into());
    }
    if m.col.len() != n {
        m.col = vec![GREY; n];
    }
    if m.nrm.len() != n || m.nrm.contains(&[0; 4]) {
        smooth(&mut m);
    }
    (m.min, m.max) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in &m.pos {
        for ((lo, hi), v) in m.min.iter_mut().zip(&mut m.max).zip(p) {
            (*lo, *hi) = (lo.min(*v), hi.max(*v));
        }
    }
    // points near the float limit overflow the size, and the frame with it
    let centre = [0, 1, 2].map(|a| (m.min[a] + m.max[a]) / 2.0);
    if m.size().iter().chain(&centre).any(|v| !v.is_finite()) {
        return Err("broken file: the model is too big to show".into());
    }
    Ok(m)
}

/// Smooth normals that keep edges sharper than CREASE: each corner averages the faces at its point
/// that turn less than CREASE from its own face, weighted by their angle there. Corners that come
/// out alike share one vertex, so points no triangle uses are dropped.
fn smooth(m: &mut Mesh) {
    const CREASE: f32 = 0.82; // cos 35°
    // weld equal points: STL repeats them per triangle, and seams in other files split them
    let weld = m.weld();
    let points = weld.iter().max().map_or(0, |&w| w as usize + 1); // ids are handed out in order
    let (face, angle): (Vec<[f32; 3]>, Vec<[f32; 3]>) = m
        .idx
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| m.pos[i as usize]);
            let n = cross(sub(b, a), sub(c, a));
            let l = len(n);
            let n = if l > 0.0 { n.map(|x| x / l) } else { [0.0; 3] };
            (n, [corner(a, b, c), corner(b, c, a), corner(c, a, b)])
        })
        .unzip();
    // the corners at each point: one list, cut by `start`
    let mut start = vec![0usize; points + 1];
    for &v in &m.idx {
        start[weld[v as usize] as usize + 1] += 1;
    }
    for i in 0..points {
        start[i + 1] += start[i];
    }
    let mut fill = start.clone();
    let mut at = vec![0u32; m.idx.len()];
    for (c, &v) in m.idx.iter().enumerate() {
        let w = weld[v as usize] as usize;
        at[fill[w]] = c as u32;
        fill[w] += 1;
    }
    drop(fill);
    let (mut pos, mut col, mut nrm) = (vec![], vec![], vec![]);
    let mut idx = vec![0u32; m.idx.len()];
    let mut fan: Vec<([f32; 3], f32)> = vec![]; // the different faces at a point, with their summed angle
    let mut made: HashMap<([i8; 4], [u8; 4]), u32> = HashMap::new(); // vertices made for the point
    for w in 0..points {
        let corners = &at[start[w]..start[w + 1]];
        fan.clear();
        for &c in corners {
            let (f, a) = (face[c as usize / 3], angle[c as usize / 3][c as usize % 3]);
            if let Some(e) = fan.iter_mut().find(|e| e.0 == f) {
                e.1 += a;
            } else if fan.len() > 1024 {
                break; // shortcut: a point under thousands of differently turned faces (a cone tip) stays flat
            } else {
                fan.push((f, a));
            }
        }
        let flat = fan.len() > 1024;
        if made.capacity() > 1024 {
            made = HashMap::new(); // clear() costs the capacity, on every later point too
        }
        made.clear();
        for &c in corners {
            let f = face[c as usize / 3];
            let mut s = [0.0; 3];
            for &(g, a) in fan.iter().filter(|e| !flat && dot(f, e.0) >= CREASE) {
                s = [0, 1, 2].map(|k| s[k] + g[k] * a);
            }
            let n = if len(s) > 0.0 { pack(s) } else { pack(f) };
            let v = m.idx[c as usize] as usize;
            let k = m.col[v];
            idx[c as usize] = *made.entry((n, k)).or_insert_with(|| {
                pos.push(m.pos[v]);
                col.push(k);
                nrm.push(n);
                pos.len() as u32 - 1
            });
        }
    }
    (m.pos, m.col, m.nrm, m.idx) = (pos, col, nrm, idx);
}

pub(crate) fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn len(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

/// The angle at `p` of the triangle p, q, r.
fn corner(p: [f32; 3], q: [f32; 3], r: [f32; 3]) -> f32 {
    let (u, v) = (sub(q, p), sub(r, p));
    len(cross(u, v)).atan2(dot(u, v))
}

/// A normal as four signed bytes, as the GPU reads it; a zero normal stays zero.
fn pack(n: [f32; 3]) -> [i8; 4] {
    let l = len(n);
    if l.is_nan() || l <= 0.0 {
        return [0; 4];
    }
    let [x, y, z] = n.map(|v| (v / l * 127.0).round() as i8);
    [x, y, z, 0]
}

fn stl(d: &[u8]) -> Result<Mesh, String> {
    let mut m = Mesh::up_z("mm");
    let n = d
        .get(80..84)
        .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let text = || -> Result<Vec<[f32; 3]>, String> {
        let mut pos = vec![];
        for l in String::from_utf8_lossy(d).lines() {
            let mut w = l.split_whitespace();
            if w.next().is_some_and(|x| x.eq_ignore_ascii_case("vertex")) {
                pos.push(three(&mut w)?);
            }
        }
        Ok(pos)
    };
    // binary files may start with "solid" too, so an exact binary size wins, and a binary file
    // padded at the end is one whose text has no points
    // some exporters write a BOM, leading blanks or "SOLID"
    let head = d.strip_prefix(b"\xef\xbb\xbf").unwrap_or(d).trim_ascii_start();
    let solid = head.get(..5).is_some_and(|h| h.eq_ignore_ascii_case(b"solid"));
    let text = match solid && d.len() != 84 + 50 * n {
        true => match text() {
            Ok(p) if p.is_empty() && n > 0 && d.len() > 84 + 50 * n => None,
            Err(_) if n > 0 && d.len() > 84 + 50 * n => None,
            res => Some(res?),
        },
        false => None,
    };
    if let Some(pos) = text {
        m.pos = pos;
    } else {
        let tris = d.get(84..84 + 50 * n).ok_or("STL file is cut short")?;
        for t in tris.as_chunks::<50>().0 {
            for k in 0..3 {
                m.pos
                    .push([0, 4, 8].map(|o| {
                        f32::from_le_bytes(t[12 + 12 * k + o..][..4].try_into().unwrap())
                    }));
            }
        }
    }
    m.pos.truncate(m.pos.len() / 3 * 3);
    m.idx = (0..m.pos.len() as u32).collect();
    Ok(m)
}

fn three<'a>(w: &mut impl Iterator<Item = &'a str>) -> Result<[f32; 3], String> {
    let mut p = [0.0; 3];
    for v in &mut p {
        *v = w
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or("bad number in file")?;
    }
    Ok(p)
}

/// 0..1 colour numbers as bytes.
fn rgb(c: [f32; 3]) -> [u8; 4] {
    let [r, g, b] = c.map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8);
    [r, g, b, 255]
}

fn obj(s: &str, dir: &Path) -> Result<Mesh, String> {
    let mut m = Mesh::up_y("");
    let mut kd = HashMap::new(); // material colours from the .mtl files
    let mut cur = None; // the colour of the material in use
    let mut tint: Vec<Option<[u8; 4]>> = vec![]; // per corner
    for l in s.lines() {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("v") => {
                m.pos.push(three(&mut w)?);
                // "v x y z r g b": colours per point (MeshLab and others)
                let c: Vec<f32> = w.filter_map(|x| x.parse().ok()).collect();
                m.col.push(match c[..] {
                    [r, g, b, ..] => rgb([r, g, b]),
                    _ => GREY,
                });
            }
            Some("f") => {
                let n = m.pos.len() as i64;
                // OBJ counts from 1, negative = from the end; ones past the end are left to `finish`
                let f = w
                    .map(|t| t.split('/').next().and_then(|i| i.parse::<i64>().ok()))
                    .map(|i| {
                        i.and_then(|i| u32::try_from(if i < 0 { n + i } else { i - 1 }).ok())
                            .ok_or("bad face in OBJ file")
                    })
                    .collect::<Result<Vec<u32>, _>>()?;
                for k in 2..f.len() {
                    m.idx.extend([f[0], f[k - 1], f[k]]);
                    tint.extend([cur; 3]);
                }
            }
            // names may hold spaces, so the rest of the line is tried whole first
            Some("mtllib") => {
                let rest = l.trim_start()[6..].trim();
                if let Some(t) = std::iter::once(rest)
                    .chain(rest.split_whitespace())
                    // lint-allow(swallowed-error): each name is a guess, and a model without its colours still shows
                    .find_map(|f| read(&dir.join(f)).ok())
                {
                    mtl(String::from_utf8_lossy(&t).trim_start_matches('\u{feff}'), &mut kd);
                }
            }
            Some("usemtl") => cur = kd.get(l.trim_start()[6..].trim()).copied(),
            _ => {}
        }
    }
    // faces in a material colour get their own copy of each point, in that colour
    let mut copies = HashMap::new();
    for (i, c) in m.idx.iter_mut().zip(tint) {
        let (Some(c), Some(&p)) = (c, m.pos.get(*i as usize)) else {
            continue;
        };
        *i = *copies.entry((*i, c)).or_insert_with(|| {
            m.pos.push(p);
            m.col.push(c);
            m.pos.len() as u32 - 1
        });
    }
    Ok(m)
}

/// Material colours (Kd) by name from a .mtl file.
fn mtl(s: &str, kd: &mut HashMap<String, [u8; 4]>) {
    let mut name = "";
    for l in s.lines().map(str::trim) {
        if let Some(n) = l.strip_prefix("newmtl") {
            name = n.trim();
        } else if let Some(c) = l.strip_prefix("Kd ")
            && let Ok(c) = three(&mut c.split_whitespace())
        {
            kd.insert(name.to_string(), rgb(c));
        }
    }
}

fn ply(d: &[u8]) -> Result<Mesh, String> {
    let end = d
        .windows(10)
        .position(|w| w == b"end_header")
        .ok_or("not a PLY file")?;
    let body = &d[d[end..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(d.len(), |i| end + i + 1)..];
    let mut big = None; // None = text, Some(true) = big-endian binary
    let head = String::from_utf8_lossy(&d[..end]); // comments may be Latin-1
    let mut elems: Vec<(&str, usize, Vec<Prop>)> = vec![]; // name, count, properties
    for l in head.lines() {
        match l.split_whitespace().collect::<Vec<_>>()[..] {
            ["format", f, ..] => big = (f != "ascii").then_some(f == "binary_big_endian"),
            ["element", name, n] => elems.push((
                name,
                n.parse().map_err(|_| "bad PLY element count")?,
                vec![],
            )),
            ["property", "list", c, t, name] => {
                elems
                    .last_mut()
                    .ok_or("bad PLY header")?
                    .2
                    .push((name, t, Some(c)))
            }
            ["property", t, name] => elems
                .last_mut()
                .ok_or("bad PLY header")?
                .2
                .push((name, t, None)),
            _ => {}
        }
    }
    let text = if big.is_none() {
        std::str::from_utf8(body).map_err(|_| "bad PLY text")?
    } else {
        ""
    };
    let mut r = Rd {
        big,
        b: body,
        at: 0,
        words: text.split_ascii_whitespace(),
    };
    let mut m = Mesh::up_z("");
    let normals = elems
        .iter()
        .any(|(e, _, p)| *e == "vertex" && p.iter().any(|p| p.0 == "nx"));
    // an element with no properties reads nothing, so its count alone could loop for ever
    for (name, count, props) in elems.iter().filter(|e| !e.2.is_empty()) {
        for _ in 0..*count {
            let (mut p, mut c, mut n) = ([0f32; 3], GREY, [0f32; 3]);
            for &(prop, ty, list) in props {
                if let Some(count_ty) = list {
                    let k = r.val(count_ty)? as usize;
                    let strips = *name == "tristrips";
                    let f = (0..k)
                        .map(|_| match r.val(ty)? {
                            v if (0.0..=u32::MAX as f64).contains(&v) => Ok(v as u32),
                            -1.0 if strips => Ok(u32::MAX), // ends a strip
                            v => Err(format!("bad PLY index {v}")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if *name == "face" && prop.starts_with("vertex_ind") {
                        for k in 2..f.len() {
                            m.idx.extend([f[0], f[k - 1], f[k]]);
                        }
                    }
                    if strips && prop.starts_with("vertex_ind") {
                        for s in f.split(|&i| i == u32::MAX) {
                            for (k, t) in s.windows(3).enumerate() {
                                // every other triangle of a strip turns the other way
                                m.idx.extend(if k % 2 == 0 { [t[0], t[1], t[2]] } else { [t[1], t[0], t[2]] });
                            }
                        }
                    }
                } else {
                    let v = r.val(ty)?;
                    let byte = (if ty.starts_with('f') || ty == "double" {
                        v * 255.0
                    } else {
                        v
                    }) as u8;
                    match (*name, prop) {
                        ("vertex", "x") => p[0] = v as f32,
                        ("vertex", "y") => p[1] = v as f32,
                        ("vertex", "z") => p[2] = v as f32,
                        ("vertex", "nx") => n[0] = v as f32,
                        ("vertex", "ny") => n[1] = v as f32,
                        ("vertex", "nz") => n[2] = v as f32,
                        ("vertex", "red") => c[0] = byte,
                        ("vertex", "green") => c[1] = byte,
                        ("vertex", "blue") => c[2] = byte,
                        _ => {}
                    }
                }
            }
            if *name == "vertex" {
                m.pos.push(p);
                m.col.push(c);
                if normals {
                    m.nrm.push(pack(n));
                }
            }
        }
    }
    Ok(m)
}

/// PLY property: name, type, and for lists the type of the count.
type Prop<'a> = (&'a str, &'a str, Option<&'a str>);

/// Reads PLY values from text words or from binary bytes.
struct Rd<'a> {
    big: Option<bool>,
    b: &'a [u8],
    at: usize,
    words: std::str::SplitAsciiWhitespace<'a>,
}

impl Rd<'_> {
    fn val(&mut self, ty: &str) -> Result<f64, String> {
        let Some(big) = self.big else {
            return self
                .words
                .next()
                .and_then(|w| w.parse().ok())
                .ok_or_else(|| "bad number in PLY file".into());
        };
        let n = match ty {
            "char" | "uchar" | "int8" | "uint8" => 1,
            "short" | "ushort" | "int16" | "uint16" => 2,
            "int" | "uint" | "float" | "int32" | "uint32" | "float32" => 4,
            "double" | "float64" => 8,
            _ => return Err(format!("unknown PLY type {ty}")),
        };
        let mut a = [0u8; 8];
        a[..n].copy_from_slice(
            self.b
                .get(self.at..self.at + n)
                .ok_or("PLY file is cut short")?,
        );
        self.at += n;
        if big {
            a[..n].reverse();
        }
        let w = [a[0], a[1], a[2], a[3]];
        Ok(match ty {
            "char" | "int8" => a[0] as i8 as f64,
            "uchar" | "uint8" => a[0] as f64,
            "short" | "int16" => i16::from_le_bytes([a[0], a[1]]) as f64,
            "ushort" | "uint16" => u16::from_le_bytes([a[0], a[1]]) as f64,
            "int" | "int32" => i32::from_le_bytes(w) as f64,
            "uint" | "uint32" => u32::from_le_bytes(w) as f64,
            "float" | "float32" => f32::from_le_bytes(w) as f64,
            _ => f64::from_le_bytes(a),
        })
    }
}

/// The unit names 3MF and AMF use.
fn unit(s: Option<&str>) -> &'static str {
    match s {
        Some("micron") => "µm",
        Some("centimeter") => "cm",
        Some("inch") => "in",
        Some("foot" | "feet") => "ft",
        Some("meter") => "m",
        _ => "mm",
    }
}

/// `dir`: the file's folder, where Bambu Studio's autosaves keep their parts as loose files.
fn three_mf(f: impl Read + Seek, dir: Option<&Path>) -> Result<Mesh, String> {
    let mut z = zip::ZipArchive::new(f).map_err(|e| format!("3MF: {e}"))?;
    let (mut models, mut root) = (HashMap::new(), None);
    for i in 0..z.len() {
        let e = z.by_index(i).map_err(|e| format!("3MF: {e}"))?;
        let name = part_name(&e.name().map_err(|e| format!("3MF: {e}"))?);
        let mut r = std::io::BufReader::new(e.take(1 << 31));
        if name.ends_with(".model") {
            let m = model_3mf(r).map_err(|e| format!("3MF {name}: {e}"))?;
            models.insert(name, m);
        } else if name == "/_rels/.rels" {
            let mut s = String::new();
            r.read_to_string(&mut s)
                .map_err(|e| format!("3MF {name}: {e}"))?;
            let d = roxmltree::Document::parse(&s).map_err(|e| format!("3MF {name}: {e}"))?;
            root = d
                .descendants()
                .find(|n| n.attribute("Type").is_some_and(|t| t.ends_with("/3dmodel")))
                .and_then(|n| n.attribute("Target"))
                .map(part_name);
        }
    }
    let root = root.unwrap_or_else(|| "/3d/3dmodel.model".to_string());
    if let Some(dir) = dir {
        loose_parts(dir, &mut models)?;
    }
    let doc = models.get(&root).ok_or("3MF file has no 3D model")?;
    let mut m = Mesh::up_z(doc.unit);
    let mut budget = NODES;
    for item in &doc.items {
        let path = item.path.as_deref().unwrap_or(&root);
        add_object(&models, path, &item.id, item.t, &mut m, 0, &mut budget)?;
    }
    Ok(m)
}

/// Adds the parts the 3MF names but does not hold, from files beside it, matched without case.
fn loose_parts(dir: &Path, models: &mut HashMap<String, Model>) -> Result<(), String> {
    loop {
        let named = models.values().flat_map(|m| {
            let parts = m.objects.values().flat_map(|o| &o.parts);
            m.items.iter().chain(parts).filter_map(|p| p.path.clone())
        });
        let missing: Vec<String> = named.filter(|p| !models.contains_key(p)).collect();
        let mut found = false;
        for name in missing {
            let mut at = dir.to_path_buf();
            for step in name.split('/').filter(|s| !s.is_empty()) {
                // lint-allow(swallowed-error): an unreadable folder is a part not found, reported where it is used
                let e = fs::read_dir(&at).ok().and_then(|mut d| {
                    d.find_map(|e| e.ok().filter(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(step)))
                });
                match e {
                    Some(e) => at = e.path(),
                    None => break,
                }
            }
            if at != dir && at.is_file() && part_name(&at.strip_prefix(dir).unwrap_or(&at).to_string_lossy()) == name {
                let bytes = read(&at)?;
                let m = if bytes.starts_with(b"PK") {
                    // Bambu zips each loose part on its own, under the same name
                    let mut z = zip::ZipArchive::new(std::io::Cursor::new(&bytes[..])).map_err(|e| format!("3MF {name}: {e}"))?;
                    let i = (0..z.len())
                        .find(|&i| z.name_for_index(i).is_some_and(|n| n.is_ok_and(|n| part_name(&n) == name)))
                        .ok_or_else(|| format!("3MF part {name} is missing"))?;
                    let e = z.by_index(i).map_err(|e| format!("3MF {name}: {e}"))?;
                    model_3mf(std::io::BufReader::new(e.take(1 << 31)))
                } else {
                    model_3mf(&bytes[..])
                };
                models.insert(name.clone(), m.map_err(|e| format!("3MF {name}: {e}"))?);
                found = true;
            }
        }
        if !found {
            return Ok(());
        }
    }
}

/// One .model part of a 3MF: its objects, each in its own frame, and what the build places.
#[derive(Default)]
struct Model {
    unit: &'static str,
    objects: HashMap<String, Object>,
    items: Vec<Placed>,
}

/// An object's own triangles, and the objects it is made of.
#[derive(Default)]
struct Object {
    pos: Vec<[f32; 3]>,
    col: Vec<[u8; 4]>,
    idx: Vec<u32>,
    parts: Vec<Placed>,
}

/// An <object> while its tags stream in.
struct Reading {
    id: String,
    o: Object,
    /// The object's colour group, for triangles that give only indices into it.
    pid: Option<String>,
    /// The object's colour, for its points.
    col: [u8; 4],
    /// Points in the file; copies for triangles in other colours come after them.
    n: u32,
    copies: HashMap<(u32, [u8; 4]), u32>,
}

/// An item or component: which object (path None = in the same part), moved how.
struct Placed {
    path: Option<String>,
    id: String,
    t: [f32; 12],
}

/// Reads a .model part as a stream: a big mesh never sits in memory as XML or as a tree.
fn model_3mf(r: impl std::io::BufRead) -> Result<Model, String> {
    let mut x = quick_xml::Reader::from_reader(r);
    x.config_mut().expand_empty_elements = true;
    let (mut buf, mut model) = (vec![], Model::default());
    let mut obj: Option<Reading> = None;
    let mut in_mesh = false; // vertices and triangles count only in an object's mesh
    // colour groups and base materials by id; 3MF lists them before the objects that use them
    let mut groups: HashMap<String, Vec<[u8; 4]>> = HashMap::new();
    let mut group: Option<(String, Vec<[u8; 4]>)> = None;
    loop {
        match x.read_event_into(&mut buf).map_err(|e| e.to_string())? {
            Event::Start(e) => match (e.local_name().as_ref(), &mut obj) {
                (b"model", _) => {
                    let [u] = attrs(&e, ["unit"])?;
                    model.unit = unit(u.as_deref());
                }
                (b"basematerials" | b"colorgroup", _) => {
                    let [id] = attrs(&e, ["id"])?;
                    group = id.map(|id| (id.into_owned(), vec![]));
                }
                (b"base" | b"color", _) => {
                    if let Some((_, g)) = &mut group {
                        let [base, color] = attrs(&e, ["displaycolor", "color"])?;
                        g.push(base.or(color).as_deref().and_then(hex_colour).unwrap_or(GREY));
                    }
                }
                (b"object", _) => {
                    let [id, pid, pindex] = attrs(&e, ["id", "pid", "pindex"])?;
                    obj = Some(Reading {
                        id: id.ok_or("object without id")?.into_owned(),
                        o: Object::default(),
                        col: colour_3mf(&groups, pid.as_deref(), pindex.as_deref()).unwrap_or(GREY),
                        pid: pid.map(Cow::into_owned),
                        n: 0,
                        copies: HashMap::new(),
                    });
                }
                (b"mesh", Some(_)) => in_mesh = true,
                (b"vertex", Some(r)) if in_mesh => {
                    let [x, y, z] = attrs(&e, ["x", "y", "z"])?;
                    r.o.pos.push([num(x.as_deref())?, num(y.as_deref())?, num(z.as_deref())?]);
                    r.o.col.push(r.col);
                    r.n += 1;
                }
                (b"triangle", Some(r)) if in_mesh => {
                    let [v1, v2, v3, pid, p1, p2, p3] =
                        attrs(&e, ["v1", "v2", "v3", "pid", "p1", "p2", "p3"])?;
                    let pid = pid.as_deref().or(r.pid.as_deref());
                    // a triangle's own colour: p1 alone colours all of it, p2 and p3 its other corners
                    let own = p1.as_deref().map(|p| [p, p2.as_deref().unwrap_or(p), p3.as_deref().unwrap_or(p)]);
                    for (k, v) in [v1, v2, v3].iter().enumerate() {
                        let mut i: u32 = num(v.as_deref())?;
                        if i >= r.n {
                            let (id, n) = (&r.id, r.n);
                            return Err(format!(
                                "object {id}: a triangle uses vertex {i}, but there are only {n}"
                            ));
                        }
                        if let Some(c) = own.and_then(|p| colour_3mf(&groups, pid, Some(p[k])))
                            && c != r.o.col[i as usize]
                        {
                            // the point in another colour: a copy of it, one per colour
                            let (pos, col) = (&mut r.o.pos, &mut r.o.col);
                            i = *r.copies.entry((i, c)).or_insert_with(|| {
                                pos.push(pos[i as usize]);
                                col.push(c);
                                pos.len() as u32 - 1
                            });
                        }
                        r.o.idx.push(i);
                    }
                }
                (b"component", Some(r)) => r.o.parts.push(placed(&e)?),
                (b"item", _) => model.items.push(placed(&e)?),
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                b"mesh" => in_mesh = false,
                b"basematerials" | b"colorgroup" => {
                    if let Some((id, g)) = group.take() {
                        groups.insert(id, g);
                    }
                }
                b"object" => {
                    if let Some(r) = obj.take() {
                        model.objects.entry(r.id).or_insert(r.o); // a second object with the same id is ignored
                    }
                }
                _ => {}
            },
            Event::Eof => return Ok(model),
            _ => {}
        }
        buf.clear();
    }
}

/// A tag's attribute values for `keys`, by local name ("p:path" is "path").
fn attrs<'a, const N: usize>(
    e: &'a BytesStart,
    keys: [&str; N],
) -> Result<[Option<Cow<'a, str>>; N], String> {
    let mut v = [const { None }; N];
    for a in e.attributes() {
        let a = a.map_err(|e| e.to_string())?;
        if a.key.as_namespace_binding().is_some() {
            continue;
        }
        if let Some(k) = keys.iter().position(|k| k.as_bytes() == a.key.local_name().as_ref()) {
            v[k] = Some(a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map_err(|e| e.to_string())?);
        }
    }
    Ok(v)
}

/// Colour `i` of group `pid`. Textures and material mixes are not read, so they stay grey.
fn colour_3mf(groups: &HashMap<String, Vec<[u8; 4]>>, pid: Option<&str>, i: Option<&str>) -> Option<[u8; 4]> {
    groups.get(pid?)?.get(i?.trim().parse::<usize>().ok()?).copied()
}

/// "#RRGGBB" or "#RRGGBBAA", sRGB like the screen; the alpha is not shown.
fn hex_colour(s: &str) -> Option<[u8; 4]> {
    let h = s.trim().strip_prefix('#').filter(|h| matches!(h.len(), 6 | 8))?;
    let b = |k: usize| u8::from_str_radix(h.get(k..k + 2)?, 16).ok();
    Some([b(0)?, b(2)?, b(4)?, 255])
}

/// An <item> or <component>.
fn placed(e: &BytesStart) -> Result<Placed, String> {
    let [id, path, t] = attrs(e, ["objectid", "path", "transform"])?;
    let tag = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    Ok(Placed {
        id: id.ok_or(format!("{tag} without objectid"))?.into_owned(),
        path: path.map(|p| part_name(&p)),
        t: transform_3mf(t.as_deref())?,
    })
}

/// Zip entry names and 3MF part paths compared the same way: leading slash, lower case.
fn part_name(s: &str) -> String {
    format!("/{}", s.trim_start_matches('/')).to_ascii_lowercase()
}

fn transform_3mf(s: Option<&str>) -> Result<[f32; 12], String> {
    let Some(s) = s else {
        return Ok(ID);
    };
    let v = s
        .split_whitespace()
        .map(|x| x.parse::<f32>().ok())
        .collect::<Option<Vec<_>>>();
    v.and_then(|v| v.try_into().ok())
        .ok_or_else(|| format!("bad 3MF transform \"{s}\""))
}

fn add_object(
    models: &HashMap<String, Model>,
    path: &str,
    id: &str,
    t: [f32; 12],
    m: &mut Mesh,
    depth: u32,
    budget: &mut u32,
) -> Result<(), String> {
    if depth > 16 {
        return Err("3MF parts nest too deep".into());
    }
    *budget = budget.checked_sub(1).ok_or("3MF has too many parts")?;
    let obj = models
        .get(path)
        .ok_or_else(|| format!("3MF part {path} is missing"))?
        .objects
        .get(id)
        .ok_or_else(|| format!("3MF object {id} is missing in {path}"))?;
    let base = m.pos.len() as u32;
    m.pos.extend(obj.pos.iter().map(|&p| apply(&t, p)));
    m.col.extend(&obj.col);
    let flip = normal_map(&t).1; // a mirrored part would come out inside out
    for &[a, b, c] in obj.idx.as_chunks::<3>().0 {
        m.idx.extend(if flip { [a, c, b] } else { [a, b, c] }.map(|i| base + i));
    }
    room(m)?;
    for c in &obj.parts {
        let p = c.path.as_deref().unwrap_or(path);
        add_object(models, p, &c.id, then(&c.t, &t), m, depth + 1, budget)?;
    }
    Ok(())
}

fn num<T: std::str::FromStr>(s: Option<&str>) -> Result<T, String> {
    s.and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| "bad number in file".into())
}

fn apply(m: &[f32; 12], p: [f32; 3]) -> [f32; 3] {
    [0, 1, 2].map(|j| p[0] * m[j] + p[1] * m[3 + j] + p[2] * m[6 + j] + m[9 + j])
}

/// The map that does `a` first, then `b`.
fn then(a: &[f32; 12], b: &[f32; 12]) -> [f32; 12] {
    let mut r = [0.0; 12];
    for i in 0..4 {
        let row = [a[3 * i], a[3 * i + 1], a[3 * i + 2]];
        let v = if i < 3 {
            [0, 1, 2].map(|j| row[0] * b[j] + row[1] * b[3 + j] + row[2] * b[6 + j])
        } else {
            apply(b, row)
        };
        r[3 * i..3 * i + 3].copy_from_slice(&v);
    }
    r
}

/// Turns `angle` radians about `axis`, in the row form of `apply`.
fn rotation(axis: [f32; 3], angle: f32) -> [f32; 12] {
    let l = len(axis);
    if l.is_nan() || l <= 0.0 {
        return ID;
    }
    let [x, y, z] = axis.map(|v| v / l);
    let (s, c) = angle.sin_cos();
    let k = 1.0 - c;
    [
        c + x * x * k,
        y * x * k + z * s,
        z * x * k - y * s,
        x * y * k - z * s,
        c + y * y * k,
        z * y * k + x * s,
        x * z * k + y * s,
        y * z * k - x * s,
        c + z * z * k,
        0.,
        0.,
        0.,
    ]
}

/// How a map turns normals: by its cofactors (the inverse transpose, up to scale), flipped when it
/// mirrors, as a mirror also turns its triangles inside out.
fn normal_map(t: &[f32; 12]) -> ([[f32; 3]; 3], bool) {
    let r = [0, 1, 2].map(|i| [t[3 * i], t[3 * i + 1], t[3 * i + 2]]);
    let mut c = [cross(r[1], r[2]), cross(r[2], r[0]), cross(r[0], r[1])];
    let mirror = dot(r[0], c[0]) < 0.0;
    if mirror {
        c = c.map(|v| v.map(|x| -x));
    }
    (c, mirror)
}

fn gltf(d: &[u8], dir: &Path) -> Result<Mesh, String> {
    // no validation: it rejects good files over parts Gyro never reads (texture extensions,
    // custom attributes); indices into the file are checked where they are used
    let g = gltf::Gltf::from_slice_without_validation(d).map_err(|e| match e.to_string() {
        // the gltf crate wants `nodes` in every scene; a scene without it is empty
        e if e.contains("missing field `nodes`") => "this glTF has an empty scene: no model in it".to_string(),
        e => format!("glTF: {e}"),
    })?;
    if g.extensions_required().any(|x| x == "KHR_draco_mesh_compression") {
        return Err(DRACO.into());
    }
    let bufs = g
        .buffers()
        .map(|b| match b.source() {
            // a meshopt fallback buffer has no data at all, and nothing reads it
            gltf::buffer::Source::Bin => Ok(Cow::Borrowed(g.blob.as_deref().unwrap_or_default())),
            gltf::buffer::Source::Uri(u) => match u.strip_prefix("data:") {
                Some(d) => base64(d.split_once(',').map_or("", |(_, b)| b)).map(Cow::Owned),
                None => read(&dir.join(unescape(u))).map(Cow::Owned),
            },
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut unpacked = 0usize;
    let views = g
        .views()
        .map(|v| {
            let b = view(&v, &bufs)?;
            // each view is checked against its own packed bytes, but many views may share them
            unpacked += if let Cow::Owned(o) = &b { o.len() } else { 0 };
            match unpacked <= d.len().saturating_mul(128) {
                true => Ok(b),
                false => Err("meshopt data unpacks to far more than the file holds".to_string()),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    // a file without scenes (the spec allows it) shows the nodes that are no one's child
    let roots: Vec<gltf::Node> = match g.default_scene().or_else(|| g.scenes().next()) {
        Some(scene) => scene.nodes().collect(),
        None => {
            let kids: std::collections::HashSet<usize> =
                g.nodes().flat_map(|n| n.children().map(|c| c.index())).collect();
            g.nodes().filter(|n| !kids.contains(&n.index())).collect()
        }
    };
    let mut m = Mesh::up_y("m");
    let mut budget = NODES;
    for n in roots {
        gltf_node(&n, &ID, &views, &mut m, &mut budget, 0)?;
    }
    Ok(m)
}

fn gltf_node(
    n: &gltf::Node,
    parent: &[f32; 12],
    views: &[Cow<[u8]>],
    m: &mut Mesh,
    budget: &mut u32,
    depth: u32,
) -> Result<(), String> {
    *budget = budget.checked_sub(1).ok_or("glTF node tree is too big")?;
    if depth > DEPTH {
        return Err("glTF nodes nest too deep (is a node its own child?)".into());
    }
    let c = n.transform().matrix(); // column-major 4x4
    let t = then(&std::array::from_fn(|i| c[i / 3][i % 3]), parent);
    let (turn, mirror) = normal_map(&t);
    for p in n.mesh().iter().flat_map(|mesh| mesh.primitives()) {
        // shortcut: lines, points and triangle strips/fans are skipped
        let (Some(pa), gltf::mesh::Mode::Triangles) = (p.get(&gltf::Semantic::Positions), p.mode()) else {
            continue;
        };
        let count = pa.count();
        let vec3 = |a: &gltf::Accessor| a.count() == count && a.dimensions().multiplicity() == 3;
        if !vec3(&pa) {
            continue;
        }
        let pos = values(&pa, views)?;
        let nrm = match p.get(&gltf::Semantic::Normals) {
            Some(a) if vec3(&a) => Some(values(&a, views)?),
            _ => None,
        };
        let vcol = match p.get(&gltf::Semantic::Colors(0)) {
            Some(a) if a.count() == count => Some((values(&a, views)?, a.dimensions().multiplicity())),
            _ => None,
        };
        let tint = p.material().pbr_metallic_roughness().base_color_factor();
        let base = m.pos.len() as u32;
        for i in 0..count {
            let at = |v: &[f64], k| v[3 * i + k] as f32;
            m.pos.push(apply(&t, [0, 1, 2].map(|k| at(&pos, k))));
            m.col.push(srgb([0, 1, 2].map(|k| {
                tint[k] * vcol.as_ref().map_or(1.0, |(v, d)| v[d * i + k] as f32)
            })));
            m.nrm.push(nrm.as_ref().map_or([0; 4], |v| {
                pack([0, 1, 2].map(|j| (0..3).map(|k| at(v, k) * turn[k][j]).sum()))
            }));
        }
        let idx: Vec<u32> = match p.indices() {
            Some(a) => values(&a, views)?.into_iter().map(|x| x as u32).collect(),
            None => (0..count as u32).collect(),
        };
        // an index past this primitive would reach into another one's points
        if idx.iter().any(|&i| i as usize >= count) {
            return Err("broken glTF: a triangle uses a point that is not there".into());
        }
        for tri in idx.as_chunks::<3>().0 {
            let [a, b, c] = tri.map(|i| base + i);
            m.idx.extend(if mirror { [a, c, b] } else { [a, b, c] });
        }
        room(m)?;
    }
    for k in n.children() {
        gltf_node(&k, &t, views, m, budget, depth + 1)?;
    }
    Ok(())
}

/// glTF colours are linear; screens and the other formats want sRGB.
fn srgb(c: [f32; 3]) -> [u8; 4] {
    rgb(c.map(|x| {
        let x = x.clamp(0.0, 1.0);
        if x <= 0.003_130_8 {
            x * 12.92
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        }
    }))
}

/// An accessor's numbers (exact for u32 indices); ints marked normalized become 0..1 or -1..1, as
/// KHR_mesh_quantization stores positions and normals.
fn values(a: &gltf::Accessor, views: &[Cow<[u8]>]) -> Result<Vec<f64>, String> {
    use gltf::accessor::DataType as T;
    let (dims, size, n) = (a.dimensions().multiplicity(), a.data_type().size(), a.count());
    // shortcut: sparse accessors are read without their sparse changes (morph targets use them, still meshes hardly)
    let Some(v) = a.view() else {
        return Err("glTF accessor holds only sparse data, which Gyro does not read".into());
    };
    let data = views.get(v.index()).ok_or("glTF accessor of a missing view")?;
    let stride = v.stride().filter(|&s| s >= dims * size).unwrap_or(dims * size);
    // the last element must end inside the view; this also caps what a bad count can allocate
    let end = n
        .checked_sub(1)
        .map_or(Some(0), |k| k.checked_mul(stride)?.checked_add(a.offset())?.checked_add(dims * size));
    if end.is_none_or(|e| e > data.len()) {
        return Err("glTF accessor runs past its data".into());
    }
    let norm = |x: f64, max: f64| if a.normalized() { (x / max).max(-1.0) } else { x };
    let mut out = Vec::with_capacity(n * dims);
    for i in 0..n {
        let e = &data[a.offset() + i * stride..];
        for k in 0..dims {
            let b = &e[k * size..];
            out.push(match a.data_type() {
                T::I8 => norm(b[0] as i8 as f64, 127.0),
                T::U8 => norm(b[0] as f64, 255.0),
                T::I16 => norm(i16::from_le_bytes([b[0], b[1]]) as f64, 32767.0),
                T::U16 => norm(u16::from_le_bytes([b[0], b[1]]) as f64, 65535.0),
                T::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
                T::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            });
        }
    }
    Ok(out)
}

/// A buffer view's bytes, unpacked first when EXT_meshopt_compression packed them.
fn view<'a>(v: &gltf::buffer::View, bufs: &'a [Cow<[u8]>]) -> Result<Cow<'a, [u8]>, String> {
    let ext = v
        .extension_value("EXT_meshopt_compression")
        .or_else(|| v.extension_value("KHR_meshopt_compression"));
    let Some(e) = ext else {
        return bufs
            .get(v.buffer().index())
            .and_then(|b| b.get(v.offset()..v.offset().checked_add(v.length())?))
            .map(Cow::Borrowed)
            .ok_or_else(|| "glTF buffer view runs past its buffer".into());
    };
    let num = |k| e.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    let word = |k| e.get(k).and_then(|x| x.as_str()).unwrap_or("NONE");
    let (count, stride, mode, filter) = (num("count"), num("byteStride"), word("mode"), word("filter"));
    let src = bufs
        .get(num("buffer"))
        .and_then(|b| b.get(num("byteOffset")..num("byteOffset").checked_add(num("byteLength"))?))
        .ok_or("meshopt data runs past its buffer")?;
    // the C decoder asserts on these instead of returning an error
    let fits = match mode {
        "ATTRIBUTES" => (4..=256).contains(&stride) && stride % 4 == 0,
        "TRIANGLES" => count % 3 == 0 && matches!(stride, 2 | 4),
        "INDICES" => matches!(stride, 2 | 4),
        _ => false,
    } && match filter {
        "NONE" => true,
        "OCTAHEDRAL" | "COLOR" => matches!(stride, 4 | 8),
        "QUATERNION" => stride == 8,
        "EXPONENTIAL" => stride % 4 == 0,
        _ => false,
    };
    // packed data takes at least 1 byte per 64 it unpacks to; a bigger claim is damage
    let size = count
        .checked_mul(stride)
        .filter(|&s| fits && s <= src.len().saturating_mul(128) + 4096)
        .ok_or("meshopt data is damaged or of an unknown kind")?;
    let mut out = vec![0u8; size];
    let (dst, src_p) = (out.as_mut_ptr().cast(), src.as_ptr());
    // SAFETY: `out` holds count * stride bytes, `src` is a live slice, and the sizes the decoder
    // asserts on were checked above
    let r = unsafe {
        match mode {
            "ATTRIBUTES" => meshopt::ffi::meshopt_decodeVertexBuffer(dst, count, stride, src_p, src.len()),
            "TRIANGLES" => meshopt::ffi::meshopt_decodeIndexBuffer(dst, count, stride, src_p, src.len()),
            _ => meshopt::ffi::meshopt_decodeIndexSequence(dst, count, stride, src_p, src.len()),
        }
    };
    if r != 0 {
        return Err(format!("meshopt data is damaged (code {r})"));
    }
    // SAFETY: as above; the filters rewrite `out` in place
    unsafe {
        match filter {
            "OCTAHEDRAL" => meshopt::ffi::meshopt_decodeFilterOct(dst, count, stride),
            "QUATERNION" => meshopt::ffi::meshopt_decodeFilterQuat(dst, count, stride),
            "EXPONENTIAL" => meshopt::ffi::meshopt_decodeFilterExp(dst, count, stride),
            "COLOR" => meshopt::ffi::meshopt_decodeFilterColor(dst, count, stride),
            _ => {}
        }
    }
    Ok(Cow::Owned(out))
}

/// Buffers written into the glTF itself, as data: URIs.
fn base64(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("bad base64 data in glTF file".into()),
        };
        acc = (acc << 6 | v as u32) & 0xffff;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// File names in glTF URIs are %-escaped ("my%20part.bin").
fn unescape(u: &str) -> String {
    let (b, mut out, mut i) = (u.as_bytes(), vec![], 0);
    while i < b.len() {
        if let Some(x) = u.get(i + 1..i + 3).filter(|_| b[i] == b'%').and_then(|h| u8::from_str_radix(h, 16).ok()) {
            out.push(x);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Object File Format: counts, points, then faces as a count and that many point numbers.
fn off(s: &str) -> Result<Mesh, String> {
    let mut lines = s
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty());
    let mut head: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    if !head.first().is_some_and(|h| h.ends_with("OFF")) {
        return Err("not an OFF file".into());
    }
    head.remove(0);
    if head.is_empty() {
        head = lines.next().unwrap_or("").split_whitespace().collect();
    }
    let (nv, nf): (usize, usize) = (num(head.first().copied())?, num(head.get(1).copied())?);
    let mut m = Mesh::up_y("");
    // shortcut: colours (COFF) and binary OFF are not read; extra numbers on a line are skipped
    for l in lines.by_ref().take(nv) {
        m.pos.push(three(&mut l.split_whitespace())?);
    }
    for l in lines.take(nf) {
        let mut w = l.split_whitespace();
        let k: usize = num(w.next())?;
        let f = w.take(k).map(|x| num(Some(x))).collect::<Result<Vec<u32>, _>>()?;
        for k in 2..f.len() {
            m.idx.extend([f[0], f[k - 1], f[k]]);
        }
    }
    Ok(m)
}

/// Additive Manufacturing Format: XML, or a zip holding the XML.
fn amf(d: &[u8]) -> Result<Mesh, String> {
    let xml = if d.starts_with(b"PK") {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(d)).map_err(|e| format!("AMF: {e}"))?;
        let mut s = String::new();
        z.by_index(0)
            .map_err(|e| format!("AMF: {e}"))?
            .take(1 << 31)
            .read_to_string(&mut s)
            .map_err(|e| format!("AMF: {e}"))?;
        Cow::Owned(s)
    } else {
        String::from_utf8_lossy(d)
    };
    let doc = roxmltree::Document::parse(&xml).map_err(|e| format!("AMF: {e}"))?;
    let mut m = Mesh::up_z(unit(doc.root_element().attribute("unit")));
    let text = |n, tag| child(n, tag).and_then(|c| c.text());
    // shortcut: constellations (placed copies) and colours are not read
    for mesh in doc.descendants().filter(|n| n.has_tag_name("mesh")) {
        let base = m.pos.len() as u32;
        for c in mesh.descendants().filter(|n| n.has_tag_name("coordinates")) {
            m.pos.push([num(text(c, "x"))?, num(text(c, "y"))?, num(text(c, "z"))?]);
        }
        let n = m.pos.len() as u32 - base;
        for t in mesh.descendants().filter(|n| n.has_tag_name("triangle")) {
            for v in ["v1", "v2", "v3"] {
                let i: u32 = num(text(t, v))?;
                if i >= n {
                    return Err("broken AMF file: a triangle uses a point that is not there".into());
                }
                m.idx.push(base + i);
            }
        }
    }
    Ok(m)
}

/// 3D Studio: a tree of chunks; points and faces sit in each object's TRIMESH chunk, already placed.
fn three_ds(d: &[u8]) -> Result<Mesh, String> {
    if !d.starts_with(&[0x4d, 0x4d]) {
        return Err("not a 3DS file".into());
    }
    let mut m = Mesh::up_z("");
    chunks_3ds(d, &mut m, 0)?;
    Ok(m)
}

fn chunks_3ds(d: &[u8], m: &mut Mesh, depth: u32) -> Result<(), String> {
    if depth > 8 {
        return Err("3DS chunks nest too deep".into());
    }
    let (mut at, mut base, mut n) = (0, m.pos.len() as u32, 0u32);
    let u16_at = |b: &[u8], i: usize| b.get(i..i + 2).map(|x| u16::from_le_bytes([x[0], x[1]]));
    while at + 6 <= d.len() {
        let id = u16::from_le_bytes([d[at], d[at + 1]]);
        let size = u32::from_le_bytes(d[at + 2..at + 6].try_into().unwrap()) as usize;
        let body = d
            .get(at + 6..at.saturating_add(size))
            .filter(|_| size >= 6)
            .ok_or("3DS file is cut short")?;
        match id {
            // MAIN, EDITOR, TRIMESH hold chunks; an OBJECT holds its name first
            0x4d4d | 0x3d3d | 0x4100 => chunks_3ds(body, m, depth + 1)?,
            0x4000 => {
                let name = body.iter().position(|&b| b == 0).map_or(body.len(), |i| i + 1);
                chunks_3ds(&body[name..], m, depth + 1)?;
            }
            0x4110 => {
                (base, n) = (m.pos.len() as u32, u16_at(body, 0).unwrap_or(0) as u32);
                for i in 0..n as usize {
                    let p = body.get(2 + 12 * i..14 + 12 * i).ok_or("3DS points are cut short")?;
                    m.pos.push([0, 4, 8].map(|o| f32::from_le_bytes(p[o..o + 4].try_into().unwrap())));
                }
            }
            0x4120 => {
                for i in 0..u16_at(body, 0).unwrap_or(0) as usize {
                    for k in 0..3 {
                        let v = u16_at(body, 2 + 8 * i + 2 * k).ok_or("3DS faces are cut short")? as u32;
                        if v >= n {
                            return Err("broken 3DS file: a face uses a point that is not there".into());
                        }
                        m.idx.push(base + v);
                    }
                }
            }
            _ => {}
        }
        at += size;
    }
    Ok(())
}

type Ids<'a, 'i> = HashMap<&'a str, roxmltree::Node<'a, 'i>>;

/// Collada: the meshes, placed by the scene's node tree (files without a scene show them as stored).
fn dae(s: &str) -> Result<Mesh, String> {
    let opt = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(s, opt).map_err(|e| format!("Collada: {e}"))?;
    let ids: Ids = doc
        .descendants()
        .filter_map(|n| Some((n.attribute("id")?, n)))
        .collect();
    let asset = child(doc.root_element(), "asset");
    let z_up = asset
        .and_then(|a| child(a, "up_axis"))
        .and_then(|u| u.text())
        .is_some_and(|t| t.trim() == "Z_UP");
    let meter: f32 = asset
        .and_then(|a| child(a, "unit"))
        .and_then(|u| u.attribute("meter")?.parse().ok())
        .unwrap_or(1.0);
    let unit = [(1.0, "m"), (0.01, "cm"), (0.001, "mm"), (0.0254, "in")]
        .into_iter()
        .find(|(f, _)| (meter - f).abs() < f * 1e-3)
        .map_or("", |u| u.1);
    let mut m = Mesh {
        z_up,
        unit,
        ..Default::default()
    };
    let mut budget = NODES;
    let scene = doc
        .descendants()
        .find(|n| n.has_tag_name("instance_visual_scene"))
        .and_then(|n| link(&ids, n, "url"))
        .or_else(|| doc.descendants().find(|n| n.has_tag_name("visual_scene")));
    match scene {
        Some(sc) => {
            for n in sc.children().filter(|c| c.has_tag_name("node")) {
                dae_node(n, &ID, &ids, &mut m, &mut budget, 0)?;
            }
        }
        None => {
            for g in doc.descendants().filter(|n| n.has_tag_name("geometry")) {
                dae_geometry(g, &ID, &ids, &mut m)?;
            }
        }
    }
    Ok(m)
}

/// The first child element named `tag`.
fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, tag: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(tag))
}

/// The element an attribute like `url="#id"` points at.
fn link<'a, 'i>(ids: &Ids<'a, 'i>, n: roxmltree::Node, attr: &str) -> Option<roxmltree::Node<'a, 'i>> {
    ids.get(n.attribute(attr)?.strip_prefix('#')?).copied()
}

fn dae_node(
    n: roxmltree::Node,
    parent: &[f32; 12],
    ids: &Ids,
    m: &mut Mesh,
    budget: &mut u32,
    depth: u32,
) -> Result<(), String> {
    *budget = budget.checked_sub(1).ok_or("Collada node tree is too big")?;
    if depth > DEPTH {
        return Err("Collada nodes nest too deep (is a node its own child?)".into());
    }
    // the node's transforms in file order; the last one applies to the points first
    let mut t = *parent;
    for c in n.children().filter(|c| c.is_element()) {
        let v: Vec<f32> = c
            .text()
            .unwrap_or("")
            .split_ascii_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        let local = match (c.tag_name().name(), &v[..]) {
            ("matrix", v) if v.len() == 16 => [
                v[0], v[4], v[8], v[1], v[5], v[9], v[2], v[6], v[10], v[3], v[7], v[11],
            ],
            ("translate", &[x, y, z]) => [1., 0., 0., 0., 1., 0., 0., 0., 1., x, y, z],
            ("scale", &[x, y, z]) => [x, 0., 0., 0., y, 0., 0., 0., z, 0., 0., 0.],
            ("rotate", &[x, y, z, a]) => rotation([x, y, z], a.to_radians()),
            _ => continue,
        };
        t = then(&local, &t);
    }
    for c in n.children() {
        match c.tag_name().name() {
            "instance_geometry" => {
                if let Some(g) = link(ids, c, "url") {
                    dae_geometry(g, &t, ids, m)?;
                    room(m)?;
                }
            }
            // a skinned model (characters): its mesh as it was bound, without the bones' pose
            "instance_controller" => {
                let skin = link(ids, c, "url").and_then(|k| child(k, "skin"));
                if let Some((s, g)) = skin.and_then(|s| Some((s, link(ids, s, "source")?))) {
                    let v: Vec<f32> = child(s, "bind_shape_matrix")
                        .and_then(|b| b.text())
                        .unwrap_or("")
                        .split_ascii_whitespace()
                        .filter_map(|x| x.parse().ok())
                        .collect();
                    let bind = match v[..] {
                        [a, b, c, d, e, f, g, h, i, j, k, l, ..] => [a, e, i, b, f, j, c, g, k, d, h, l],
                        _ => ID,
                    };
                    dae_geometry(g, &then(&bind, &t), ids, m)?;
                    room(m)?;
                }
            }
            "instance_node" => {
                if let Some(k) = link(ids, c, "url") {
                    dae_node(k, &t, ids, m, budget, depth + 1)?;
                }
            }
            "node" => dae_node(c, &t, ids, m, budget, depth + 1)?,
            _ => {}
        }
    }
    Ok(())
}

fn dae_geometry(g: roxmltree::Node, t: &[f32; 12], ids: &Ids, m: &mut Mesh) -> Result<(), String> {
    let Some(mesh) = g.children().find(|c| c.has_tag_name("mesh")) else {
        return Ok(()); // splines and the like
    };
    // the points: <vertices> names the POSITION source, a float_array read `stride` numbers at a time
    let src = mesh
        .children()
        .find(|c| c.has_tag_name("vertices"))
        .and_then(|v| v.children().find(|i| i.attribute("semantic") == Some("POSITION")))
        .and_then(|i| link(ids, i, "source"))
        .ok_or("Collada mesh without points")?;
    let stride = src
        .descendants()
        .find(|n| n.has_tag_name("accessor"))
        .and_then(|a| a.attribute("stride")?.parse().ok())
        .unwrap_or(3usize)
        .max(3);
    let nums = src
        .descendants()
        .find(|n| n.has_tag_name("float_array"))
        .and_then(|f| f.text())
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(|x| x.parse::<f32>().map_err(|_| "bad number in Collada file"))
        .collect::<Result<Vec<_>, _>>()?;
    let base = m.pos.len() as u32;
    for p in nums.chunks_exact(stride) {
        m.pos.push(apply(t, [p[0], p[1], p[2]]));
    }
    let n = m.pos.len() as u32 - base;
    let flip = normal_map(t).1;
    let ints = |e: Option<roxmltree::Node>| {
        e.and_then(|e| e.text())
            .unwrap_or("")
            .split_ascii_whitespace()
            .map(|x| x.parse::<u32>().map_err(|_| "bad number in Collada file".to_string()))
            .collect::<Result<Vec<_>, _>>()
    };
    // shortcut: tristrips, trifans and holes (<ph>) are skipped
    for prim in mesh
        .children()
        .filter(|c| matches!(c.tag_name().name(), "triangles" | "polylist" | "polygons"))
    {
        let inputs: Vec<_> = prim.children().filter(|c| c.has_tag_name("input")).collect();
        let offset = |i: &roxmltree::Node| i.attribute("offset").and_then(|o| o.parse::<usize>().ok());
        let step = inputs.iter().filter_map(offset).max().unwrap_or(0) + 1;
        let off = inputs
            .iter()
            .find(|i| i.attribute("semantic") == Some("VERTEX"))
            .and_then(offset)
            .unwrap_or(0);
        let p = |e| ints(e).map(|v| v.chunks_exact(step).map(|c| c[off]).collect::<Vec<_>>());
        // the faces as point numbers in a row, and how many points each face takes
        let (pts, sizes): (Vec<u32>, Vec<usize>) = match prim.tag_name().name() {
            "triangles" => {
                let pts = p(child(prim, "p"))?;
                let k = pts.len() / 3;
                (pts, vec![3; k])
            }
            "polylist" => (p(child(prim, "p"))?, ints(child(prim, "vcount"))?.into_iter().map(|x| x as usize).collect()),
            _ => {
                let faces = prim
                    .children()
                    .filter(|c| c.has_tag_name("p"))
                    .map(|e| p(Some(e)))
                    .collect::<Result<Vec<_>, _>>()?;
                let sizes = faces.iter().map(Vec::len).collect();
                (faces.concat(), sizes)
            }
        };
        let mut at = 0;
        for k in sizes {
            let f = pts.get(at..at + k).ok_or("broken Collada file: faces run past their points")?;
            at += k;
            if f.iter().any(|&i| i >= n) {
                return Err("broken Collada file: a face uses a point that is not there".into());
            }
            for j in 2..f.len() {
                let (b, c) = if flip { (f[j], f[j - 1]) } else { (f[j - 1], f[j]) };
                m.idx.extend([base + f[0], base + b, base + c]);
            }
        }
    }
    Ok(())
}

/// A VRML or X3D node, as far as Gyro reads one: its numbers by field name and its child nodes.
#[derive(Default)]
struct Vnode {
    kind: String,
    nums: HashMap<String, Vec<f32>>,
    kids: Vec<Rc<Vnode>>,
}

/// VRML 2.0 (VRML97): Transforms placing Shapes, by the same reading as X3D.
fn vrml(s: &str) -> Result<Mesh, String> {
    if !s.starts_with("#VRML V2.0") {
        return Err("Gyro reads VRML 2.0 (VRML97) files; this one is older".into());
    }
    let mut p = Vrml {
        toks: vrml_tokens(s),
        at: 0,
        defs: HashMap::new(),
    };
    let mut root = Vnode::default();
    while p.at < p.toks.len() {
        p.value(&mut root, "children", 0)?;
    }
    v_scene(&root)
}

/// Words, numbers, quoted strings and brackets; commas count as spaces, # starts a comment.
fn vrml_tokens(s: &str) -> Vec<&str> {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    let stop = |c: u8| c.is_ascii_whitespace() || b",{}[]#\"".contains(&c);
    while i < b.len() {
        let start = i;
        match b[i] {
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'{' | b'}' | b'[' | b']' => {
                i += 1;
                out.push(&s[start..i]);
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
                out.push(s.get(start..i).unwrap_or("\"\""));
            }
            c if stop(c) => i += 1,
            _ => {
                while i < b.len() && !stop(b[i]) {
                    i += 1;
                }
                out.push(&s[start..i]);
            }
        }
    }
    out
}

struct Vrml<'a> {
    toks: Vec<&'a str>,
    at: usize,
    defs: HashMap<&'a str, Rc<Vnode>>,
}

impl<'a> Vrml<'a> {
    fn next(&mut self) -> &'a str {
        let t = self.toks.get(self.at).copied().unwrap_or("");
        self.at += 1;
        t
    }

    fn peek(&self) -> &'a str {
        self.toks.get(self.at).copied().unwrap_or("")
    }

    /// A number token; SFInt32 values (SFImage pixels) may be hex.
    fn parse_number(t: &str) -> Result<f32, String> {
        let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"));
        match hex {
            Some(h) => i64::from_str_radix(h, 16).map(|v| v as f32).map_err(|e| format!("VRML number {t}: {e}")),
            None => t.parse().map_err(|e| format!("VRML number {t}: {e}")),
        }
    }

    fn number(t: &str) -> bool {
        t.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
    }

    /// One value of `field` (or one statement): numbers, a node, DEF/USE, a [list]; strings and
    /// TRUE/FALSE are passed over, as are PROTO definitions and ROUTEs.
    fn value(&mut self, into: &mut Vnode, field: &str, depth: u32) -> Result<(), String> {
        if depth > 200 {
            return Err("VRML file nests too deep".into());
        }
        match self.next() {
            "DEF" => {
                let name = self.next();
                if let Some(n) = self.node(depth)? {
                    self.defs.insert(name, n.clone());
                    into.kids.push(n);
                }
            }
            "USE" => {
                let name = self.next();
                if let Some(n) = self.defs.get(name).cloned() {
                    into.kids.push(n);
                }
            }
            "PROTO" | "EXTERNPROTO" => {
                self.next();
                self.skip();
                self.skip();
            }
            "ROUTE" => self.at += 3,
            "[" => {
                while !matches!(self.peek(), "]" | "") {
                    self.value(into, field, depth + 1)?;
                }
                self.next();
            }
            t if Self::number(t) => {
                let v = into.nums.entry(field.to_string()).or_default();
                v.push(Self::parse_number(t)?);
                while Self::number(self.peek()) {
                    v.push(Self::parse_number(self.next())?);
                }
            }
            _ if self.peek() == "{" => {
                self.at -= 1;
                if let Some(n) = self.node(depth)? {
                    into.kids.push(n);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Reads one node and its fields; None when the word is not followed by `{`, so not a node.
    fn node(&mut self, depth: u32) -> Result<Option<Rc<Vnode>>, String> {
        let kind = self.next();
        if self.next() != "{" {
            return Ok(None);
        }
        let mut n = Vnode {
            kind: kind.into(),
            ..Default::default()
        };
        loop {
            match self.next() {
                "}" | "" => break,
                "ROUTE" => self.at += 3,
                _ if self.peek() == "IS" => self.at += 2,
                field => self.value(&mut n, field, depth + 1)?,
            }
        }
        Ok(Some(Rc::new(n)))
    }

    /// Passes over one word or one bracketed group.
    fn skip(&mut self) {
        let mut level = 0;
        loop {
            match self.next() {
                "[" | "{" => level += 1,
                "]" | "}" => level -= 1,
                "" => return,
                _ => {}
            }
            if level <= 0 {
                return;
            }
        }
    }
}

/// X3D (XML): elements are nodes, numeric attributes their fields.
fn x3d(s: &str) -> Result<Mesh, String> {
    let opt = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(s, opt).map_err(|e| format!("X3D: {e}"))?;
    v_scene(&*x3d_node(doc.root_element(), &mut HashMap::new(), 0)?)
}

fn x3d_node(e: roxmltree::Node, defs: &mut HashMap<String, Rc<Vnode>>, depth: u32) -> Result<Rc<Vnode>, String> {
    if depth > 200 {
        return Err("X3D file nests too deep".into());
    }
    if let Some(n) = e.attribute("USE").and_then(|u| defs.get(u)) {
        return Ok(n.clone());
    }
    let mut n = Vnode {
        kind: e.tag_name().name().into(),
        ..Default::default()
    };
    for a in e.attributes() {
        let v: Option<Vec<f32>> = a
            .value()
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|x| !x.is_empty())
            .map(|x| x.parse().ok())
            .collect();
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            n.nums.insert(a.name().into(), v);
        }
    }
    for c in e.children().filter(|c| c.is_element()) {
        n.kids.push(x3d_node(c, defs, depth + 1)?);
    }
    let n = Rc::new(n);
    if let Some(d) = e.attribute("DEF") {
        defs.insert(d.into(), n.clone());
    }
    Ok(n)
}

fn v_scene(root: &Vnode) -> Result<Mesh, String> {
    let mut m = Mesh::up_y("");
    let mut budget = NODES;
    v_walk(root, &ID, &mut m, &mut budget)?;
    Ok(m)
}

/// Places the shapes under a node: Transforms move them, Switch and LOD show one child.
fn v_walk(n: &Vnode, t: &[f32; 12], m: &mut Mesh, budget: &mut u32) -> Result<(), String> {
    *budget = budget.checked_sub(1).ok_or("the scene has too many nodes")?;
    let get = |k: &str, d: &[f32]| -> Vec<f32> {
        n.nums.get(k).filter(|v| v.len() >= d.len()).map_or(d.to_vec(), |v| v[..d.len()].to_vec())
    };
    match n.kind.as_str() {
        "Transform" => {
            let (tr, c, r, s) = (
                get("translation", &[0.; 3]),
                get("center", &[0.; 3]),
                get("rotation", &[0., 0., 1., 0.]),
                get("scale", &[1.; 3]),
            );
            let shift = |v: &[f32], k: f32| [1., 0., 0., 0., 1., 0., 0., 0., 1., k * v[0], k * v[1], k * v[2]];
            // shortcut: scaleOrientation is not applied
            let parts = [
                shift(&c, -1.0),
                [s[0], 0., 0., 0., s[1], 0., 0., 0., s[2], 0., 0., 0.],
                rotation([r[0], r[1], r[2]], r[3]),
                shift(&c, 1.0),
                shift(&tr, 1.0),
            ];
            let t = then(&parts.iter().fold(ID, |a, p| then(&a, p)), t);
            for k in &n.kids {
                v_walk(k, &t, m, budget)?;
            }
        }
        "Shape" => {
            v_shape(n, t, m)?;
            room(m)?;
        }
        "Switch" => {
            let i = get("whichChoice", &[-1.0])[0];
            if let Some(k) = n.kids.get(i as usize).filter(|_| i >= 0.0) {
                v_walk(k, t, m, budget)?;
            }
        }
        "LOD" => {
            if let Some(k) = n.kids.first() {
                v_walk(k, t, m, budget)?;
            }
        }
        // shortcut: Inline files and PROTO instances are not followed
        _ => {
            for k in &n.kids {
                v_walk(k, t, m, budget)?;
            }
        }
    }
    Ok(())
}

fn v_shape(n: &Vnode, t: &[f32; 12], m: &mut Mesh) -> Result<(), String> {
    let find = |n: &Vnode, kinds: &[&str]| n.kids.iter().find(|k| kinds.contains(&k.kind.as_str())).cloned();
    let col = find(n, &["Appearance"])
        .and_then(|a| find(&a, &["Material"]))
        .and_then(|mt| mt.nums.get("diffuseColor").filter(|c| c.len() >= 3).map(|c| rgb([c[0], c[1], c[2]])))
        .unwrap_or(GREY);
    let kinds = ["IndexedFaceSet", "IndexedTriangleSet", "TriangleSet", "Box", "Sphere", "Cylinder", "Cone"];
    let Some(g) = find(n, &kinds) else {
        return Ok(());
    };
    let one = |k: &str, d: f32| g.nums.get(k).and_then(|v| v.first().copied()).unwrap_or(d);
    let (pts, faces): (Vec<[f32; 3]>, Vec<Vec<u32>>) = match g.kind.as_str() {
        "Box" => {
            let s = g.nums.get("size").filter(|s| s.len() >= 3).map_or([1.0; 3], |s| [s[0], s[1], s[2]].map(|v| v / 2.0));
            let pts = (0..8).map(|i: u32| [0usize, 1, 2].map(|k| if i >> k & 1 == 1 { s[k] } else { -s[k] })).collect();
            let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
            (pts, quads.iter().map(|q| q.to_vec()).collect())
        }
        "Sphere" => {
            let r = one("radius", 1.0);
            lathe(&(0..=16).map(|i| { let a = i as f32 * std::f32::consts::PI / 16.0; [r * a.sin(), -r * a.cos()] }).collect::<Vec<_>>())
        }
        "Cylinder" => {
            let (r, h) = (one("radius", 1.0), one("height", 2.0) / 2.0);
            lathe(&[[0.0, -h], [r, -h], [r, h], [0.0, h]])
        }
        "Cone" => {
            let (r, h) = (one("bottomRadius", 1.0), one("height", 2.0) / 2.0);
            lathe(&[[0.0, -h], [r, -h], [0.0, h]])
        }
        kind => {
            let p = find(&g, &["Coordinate", "CoordinateDouble"]).and_then(|c| c.nums.get("point").cloned());
            let pts: Vec<[f32; 3]> = p.unwrap_or_default().as_chunks::<3>().0.to_vec();
            let ints = |k| g.nums.get(k).map_or(vec![], |v| v.iter().map(|&x| x as u32).collect::<Vec<_>>());
            let faces = match kind {
                // -1 ends each face
                "IndexedFaceSet" => g.nums.get("coordIndex").map_or(vec![], |ci| {
                    ci.split(|&x| x < 0.0).filter(|f| !f.is_empty()).map(|f| f.iter().map(|&x| x as u32).collect()).collect()
                }),
                "IndexedTriangleSet" => ints("index").as_chunks::<3>().0.iter().map(|c| c.to_vec()).collect(),
                _ => (0..pts.len() as u32 / 3).map(|i| vec![3 * i, 3 * i + 1, 3 * i + 2]).collect(),
            };
            (pts, faces)
        }
    };
    let base = m.pos.len() as u32;
    let flip = normal_map(t).1;
    for p in &pts {
        m.pos.push(apply(t, *p));
        m.col.push(col);
    }
    for f in faces {
        if f.iter().any(|&i| i as usize >= pts.len()) {
            return Err("broken VRML/X3D file: a face uses a point that is not there".into());
        }
        for k in 2..f.len() {
            let (b, c) = if flip { (f[k], f[k - 1]) } else { (f[k - 1], f[k]) };
            m.idx.extend([base + f[0], base + b, base + c]);
        }
    }
    Ok(())
}

/// A profile of (radius, height) points turned about the Y axis: spheres, cylinders, cones.
fn lathe(prof: &[[f32; 2]]) -> (Vec<[f32; 3]>, Vec<Vec<u32>>) {
    const N: u32 = 32;
    let pts = prof
        .iter()
        .flat_map(|&[r, y]| {
            (0..N).map(move |j| {
                let (s, c) = (j as f32 * std::f32::consts::TAU / N as f32).sin_cos();
                [r * c, y, -r * s]
            })
        })
        .collect();
    let faces = (0..prof.len() as u32 - 1)
        .flat_map(|i| (0..N).map(move |j| vec![i * N + j, i * N + (j + 1) % N, (i + 1) * N + (j + 1) % N, (i + 1) * N + j]))
        .collect();
    (pts, faces)
}

/// A new file name in the per-user runtime folder, which only this user can write, so nobody can
/// plant a link at the name; the thumbnailer sandbox has no such folder but a private /tmp.
fn scratch(ext: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!(
        "gyro-{}-{}.{ext}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// When converters must be done by, from CONVERT_SECS; None = no limit.
fn deadline() -> Option<Instant> {
    match CONVERT_SECS.load(Ordering::Relaxed) {
        0 => None,
        s => Some(Instant::now() + Duration::from_secs(s)),
    }
}

/// Runs a converter that writes `out` and returns what it wrote, or the last line it printed on error.
fn convert(mut cmd: Command, out: &Path, who: &str, until: Option<Instant>) -> Result<Vec<u8>, String> {
    let log = out.with_extension("log");
    let res = run(&mut cmd, out, &log, who, until);
    // lint-allow(drop-call-result): a converter that failed may not have written them; a leftover is
    // one file in the user's runtime folder or the sandbox's private /tmp
    let _ = fs::remove_file(out);
    // lint-allow(drop-call-result): the same goes for the log
    let _ = fs::remove_file(&log);
    res
}

fn run(cmd: &mut Command, out: &Path, log: &Path, who: &str, until: Option<Instant>) -> Result<Vec<u8>, String> {
    // a file, not a pipe: a chatty converter cannot fill it and stall
    let err = fs::File::create(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(err)
        .spawn()
        .map_err(|e| format!("{who} did not start: {e}"))?;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if until.is_some_and(|u| Instant::now() > u) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{who} took longer than {} s", CONVERT_SECS.load(Ordering::Relaxed)));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    match fs::read(out) {
        Ok(b) if status.success() => Ok(b),
        _ => {
            // lint-allow(result-to-default): with no log to read, the message below says it could not convert
            let text = fs::read_to_string(log).unwrap_or_default();
            let last = text.lines().rev().map(str::trim).find(|l| !l.is_empty());
            Err(format!("{who}: {}", last.unwrap_or("could not convert the file")))
        }
    }
}

/// CAD and design files: SolidCraft's CLI writes a GLB (body colours kept) that we then read.
fn cad(path: &Path) -> Result<Mesh, String> {
    let input = path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let until = deadline(); // the retry below shares the first run's time
    let run = |allow_errors: bool| {
        let out = scratch("glb");
        let mut cmd = Command::new("solidcraft-cli");
        cmd.arg("run").arg("--in").arg(&input).arg("--out").arg(&out).arg("--quiet");
        if allow_errors {
            cmd.arg("--allow-errors");
        }
        convert(cmd, &out, "solidcraft-cli", until)
    };
    let (bytes, note) = match run(false) {
        Ok(b) => (b, String::new()),
        Err(e) if e.starts_with("solidcraft-cli did not start") => return Err(format!("CAD files open through SolidCraft, but {e}")),
        Err(e) if e.starts_with("solidcraft-cli took longer") => return Err(e),
        // a design with a feature SolidCraft cannot rebuild still shows as far as it gets
        Err(e) => (run(true).map_err(|_| e.clone())?, format!("SolidCraft could not rebuild all of it: {e}")),
    };
    // SolidCraft's GLB is in metres, as glTF wants; CAD people think in millimetres
    let mut m = gltf(&bytes, Path::new("."))?;
    m.note = note;
    for p in &mut m.pos {
        *p = p.map(|v| v * 1000.0);
    }
    m.unit = "mm";
    Ok(m)
}

/// FBX, .blend, Alembic and Draco-packed glTF: Blender reads them and writes a plain GLB.
fn blender(path: &Path) -> Result<Mesh, String> {
    const PY: &str = "import bpy, sys
src, dst = sys.argv[sys.argv.index('--') + 1:]
ext = src.rsplit('.', 1)[-1].lower()
if ext != 'blend':
    bpy.ops.wm.read_factory_settings(use_empty=True)
    {'fbx': bpy.ops.import_scene.fbx, 'abc': bpy.ops.wm.alembic_import}.get(ext, bpy.ops.import_scene.gltf)(filepath=src)
bpy.ops.export_scene.gltf(filepath=dst, export_format='GLB', export_apply=True, export_animations=False, export_image_format='NONE')
";
    let input = path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let out = scratch("glb");
    let mut cmd = Command::new("blender");
    // -Y: never run the scripts a .blend file may carry
    cmd.args(["-b", "-Y", "--factory-startup", "-noaudio"]);
    if input.extension().is_some_and(|e| e.eq_ignore_ascii_case("blend")) {
        cmd.arg(&input);
    }
    cmd.args(["--python-exit-code", "1", "--python-expr", PY, "--"])
        .arg(&input)
        .arg(&out);
    let bytes = convert(cmd, &out, "Blender", deadline()).map_err(|e| {
        if e.starts_with("Blender did not start") {
            format!("FBX, .blend and Alembic files open through Blender, but {e}")
        } else {
            e
        }
    })?;
    gltf(&bytes, Path::new("."))
}

/// The preview picture SolidCraft saves inside a design file, if there is one.
pub fn saved_preview(path: &Path) -> Option<Vec<u8>> {
    // lint-allow(swallowed-error): no picture is the answer for any file that is not a readable zip
    let mut z = zip::ZipArchive::new(fs::File::open(path).ok()?).ok()?;
    let mut b = vec![];
    z.by_name("cache/thumbnail.png")
        .ok()?
        .take(64 << 20)
        .read_to_end(&mut b)
        .ok()?;
    b.starts_with(b"\x89PNG").then_some(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn every_listed_type_has_a_reader() {
        // the converters' types are only listed, so they are not started here
        assert!(CAD.iter().chain(&BLENDER).all(|e| EXTS.contains(e)));
        for ext in EXTS.iter().filter(|e| !CAD.contains(e) && !BLENDER.contains(e)) {
            let e = read_any(Path::new(&format!("/nonexistent/x.{ext}"))).err().unwrap();
            assert!(!e.contains("does not know"), ".{ext}: {e}");
        }
    }

    #[test]
    fn measure_finds_volume_area_and_holes() {
        // a 2 mm cube with every triangle on its own corners, as in STL
        let faces = [
            [0, 2, 3], [0, 3, 1], [4, 5, 7], [4, 7, 6], [0, 1, 5], [0, 5, 4],
            [2, 6, 7], [2, 7, 3], [0, 4, 6], [0, 6, 2], [1, 3, 7], [1, 7, 5],
        ];
        let corner = |i: u32| [i & 1, i >> 1 & 1, i >> 2 & 1].map(|b| b as f32 * 2.0 + 10.0);
        let mut m = Mesh::up_z("mm");
        m.pos = faces.iter().flatten().map(|&i| corner(i)).collect();
        m.idx = (0..36).collect();
        let k = m.measure();
        assert!((k.volume - 8.0).abs() < 1e-9 && (k.area - 24.0).abs() < 1e-9);
        assert_eq!(k.open_edges, 0);
        assert_eq!(k.text("mm"), "volume 8.00 mm³   area 24.00 mm²");
        m.idx.truncate(33); // one triangle gone: a hole with 3 edges
        assert_eq!(m.measure().open_edges, 3);
        assert_eq!(m.measure().text(""), "not closed: 3 open edges   area 22.00");
    }

    #[test]
    fn edge_lines_are_the_cube_edges_and_hole_rims() {
        let faces = [
            [0, 2, 3], [0, 3, 1], [4, 5, 7], [4, 7, 6], [0, 1, 5], [0, 5, 4],
            [2, 6, 7], [2, 7, 3], [0, 4, 6], [0, 6, 2], [1, 3, 7], [1, 7, 5],
        ];
        let corner = |i: u32| [i & 1, i >> 1 & 1, i >> 2 & 1].map(|b| b as f32);
        let mut m = Mesh::up_z("mm");
        m.pos = faces.iter().flatten().map(|&i| corner(i)).collect();
        m.idx = (0..36).collect();
        assert_eq!(m.edge_lines().len(), 24, "the 12 cube edges, not the face diagonals");
        m.idx.truncate(33);
        assert_eq!(m.edge_lines().len(), 26, "the hole's diagonal rim joins them");
        // two triangles folded 20°: no edge but the 4 open rims
        let (s, c) = 20f32.to_radians().sin_cos();
        m.pos = vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 0.], [0., 1., 0.], [-c, 0., s]];
        m.idx = vec![0, 1, 2, 3, 4, 5];
        assert_eq!(m.edge_lines().len(), 8, "4 open sides; the shallow fold is no edge");
    }

    #[test]
    fn stl_binary_and_text() {
        let mut b = b"solid but binary".to_vec();
        b.resize(80, 0);
        b.extend(1u32.to_le_bytes());
        b.extend([0u8; 12]);
        for v in [0f32, 0., 0., 1., 0., 0., 0., 2., 0.] {
            b.extend(v.to_le_bytes());
        }
        b.extend([0u8; 2]);
        let m = stl(&b).and_then(finish).unwrap();
        assert_eq!((m.idx.as_slice(), m.size()), (&[0, 1, 2][..], [1., 2., 0.]));
        assert!(stl(&b[..100]).and_then(finish).is_err());
        let t = "solid x\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid x\n";
        assert_eq!(stl(t.as_bytes()).and_then(finish).unwrap().pos.len(), 3);
    }

    #[test]
    fn obj_quads_negative_indices_and_material_colours() {
        let m = obj("v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1/1/1 2/2/1 3/3/1 4/4/1\nf -4 -2 -1\n", Path::new("."))
            .and_then(finish)
            .unwrap();
        // flat: all six corners share one normal, so the four points stay four
        assert_eq!((m.pos.len(), m.idx.len()), (4, 9));
        assert!(m.nrm.iter().all(|n| *n == [0, 0, 127, 0]));
        assert!(
            obj("v 0 0 0\nv 1 0 0\nv 0 1 0\nf 0 1 2\n", Path::new("."))
                .and_then(finish)
                .is_err(),
            "OBJ counts from 1"
        );
        // lint-allow(fixed-temp-path): the process id makes it one folder per run; the test removes it
        let dir = std::env::temp_dir().join(format!("gyro-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("my parts.mtl"), "newmtl red\nKd 1 0 0\n").unwrap();
        let m = obj("mtllib my parts.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nusemtl red\nf 1 2 3\n", &dir)
            .and_then(finish)
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(m.col.iter().all(|c| *c == [255, 0, 0, 255]), "{:?}", m.col);
    }

    #[test]
    fn smooth_keeps_cube_edges_sharp_and_rounds_a_shallow_fold() {
        // a cube from STL: 8 points, 3 faces at each, all corners 90° apart -> 24 vertices
        let v = [[0., 0., 0.], [1., 0., 0.], [1., 1., 0.], [0., 1., 0.], [0., 0., 1.], [1., 0., 1.], [1., 1., 1.], [0., 1., 1.]];
        let q = [[0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4], [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7]];
        let mut m = Mesh::up_z("");
        for f in q {
            for t in [[f[0], f[1], f[2]], [f[0], f[2], f[3]]] {
                m.pos.extend(t.map(|i| v[i]));
            }
        }
        m.idx = (0..36).collect();
        let m = finish(m).unwrap();
        assert_eq!(m.pos.len(), 24);
        assert!(m.nrm.iter().all(|n| n.iter().filter(|&&x| x != 0).count() == 1), "axis normals only");
        // two faces folded by 20°: the shared edge is smoothed, one normal between them
        let a = 20f32.to_radians();
        let mut m = Mesh::up_y("");
        m.pos = vec![[0., 0., 0.], [0., 1., 0.], [-1., 0., 0.], [a.cos(), 0., a.sin()]];
        m.idx = vec![0, 1, 2, 1, 0, 3];
        let m = finish(m).unwrap();
        assert_eq!(m.pos.len(), 4);
        let mid = m.nrm[m.idx[0] as usize];
        assert!(mid[0] < 0 && mid[2] > 100, "{mid:?}");
    }

    #[test]
    fn ply_text_and_both_binaries() {
        let head = |f: &str| {
            format!(
                "ply\nformat {f} 1.0\ncomment x\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\n\
                 property uchar red\nproperty uchar green\nproperty uchar blue\nelement face 1\n\
                 property list uchar int vertex_indices\nend_header\n"
            )
        };
        let t = head("ascii") + "0 0 0 255 0 0\n1 0 0 255 0 0\n0 1 0 255 0 0\n3 0 1 2\n";
        let m = ply(t.as_bytes()).and_then(finish).unwrap();
        assert_eq!(
            (m.idx.as_slice(), m.col[2]),
            (&[0, 1, 2][..], [255, 0, 0, 255])
        );
        for big in [false, true] {
            let mut b = head(if big {
                "binary_big_endian"
            } else {
                "binary_little_endian"
            })
            .into_bytes();
            for p in &m.pos {
                for v in p {
                    b.extend(if big {
                        v.to_be_bytes()
                    } else {
                        v.to_le_bytes()
                    });
                }
                b.extend([255, 0, 0]);
            }
            b.push(3);
            for i in [0i32, 1, 2] {
                b.extend(if big {
                    i.to_be_bytes()
                } else {
                    i.to_le_bytes()
                });
            }
            let m2 = ply(&b).and_then(finish).unwrap();
            assert_eq!((&m2.pos, &m2.idx, &m2.col), (&m.pos, &m.idx, &m.col));
        }
    }

    #[test]
    fn three_mf_part_in_other_file_turned_then_moved() {
        let ns = r#"xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06""#;
        let files = [
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Target="/3D/3dmodel.model" Id="r0" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/></Relationships>"#.to_string(),
            ),
            (
                "3D/3dmodel.model",
                // the part is turned 90° about Z and moved +10 x, then the build item moves it +5 y
                format!(r#"<model unit="millimeter" {ns}><resources><object id="2"><components><component p:path="/3D/Objects/part.model" objectid="1" transform="0 1 0 -1 0 0 0 0 1 10 0 0"/></components></object></resources><build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 0 5 0"/></build></model>"#),
            ),
            (
                "3D/Objects/part.model",
                format!(r#"<model {ns}><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources></model>"#),
            ),
        ];
        let m = three_mf(zip_3mf(&files), None).and_then(finish).unwrap();
        assert_eq!(m.pos, [[10., 5., 0.], [10., 6., 0.], [9., 5., 0.]]);
        assert_eq!((m.idx.as_slice(), m.unit), (&[0, 1, 2][..], "mm"));
        // a Bambu autosave: the part lies beside the file, in a folder of other case, plain or zipped
        // lint-allow(fixed-temp-path): the process id makes it one folder per run; the test removes it
        let dir = std::env::temp_dir().join(format!("gyro-loose-{}", std::process::id()));
        fs::create_dir_all(dir.join("3d/objects")).unwrap();
        let part = dir.join("3d/objects/PART.model");
        for body in [files[2].1.as_bytes().to_vec(), zip_3mf(&files[2..]).into_inner()] {
            fs::write(&part, body).unwrap();
            let m = three_mf(zip_3mf(&files[..2]), Some(&dir)).and_then(finish).unwrap();
            assert_eq!(m.pos, [[10., 5., 0.], [10., 6., 0.], [9., 5., 0.]]);
        }
        fs::remove_dir_all(&dir).unwrap();
        assert!(three_mf(zip_3mf(&files[..2]), None).is_err_and(|e| e.contains("missing")));
    }

    fn zip_3mf(files: &[(&str, String)]) -> std::io::Cursor<Vec<u8>> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, body) in files {
            w.start_file(*name, o).unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap()
    }

    #[test]
    fn three_mf_colours_for_objects_triangles_and_corners() {
        // object red (base material 0); triangle 2 green from the colour group; triangle 3 per corner
        // from the object's base materials: blue, red, blue; the group's second colour has an alpha
        let model = r##"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:m="http://schemas.microsoft.com/3dmanufacturing/material/2015/02"><resources>
            <basematerials id="1"><base name="red" displaycolor="#FF0000"/><base name="blue" displaycolor="#0000ffFF"/></basematerials>
            <m:colorgroup id="2"><m:color color="#00FF00"/><m:color color="#FFFFFF80"/></m:colorgroup>
            <object id="3" pid="1" pindex="0"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><vertex x="1" y="1" z="0"/></vertices>
            <triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="1" v2="3" v3="2" pid="2" p1="0"/><triangle v1="0" v2="2" v3="3" p1="1" p2="0" p3="1"/><triangle v1="3" v2="1" v3="0" pid="2" p1="1"/></triangles></mesh></object>
            </resources><build><item objectid="3"/></build></model>"##;
        let m = three_mf(zip_3mf(&[("3D/3dmodel.model", model.to_string())]), None).unwrap();
        let (r, g, b, w) = ([255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255; 4]);
        let corners: Vec<_> = m.idx.iter().map(|&i| m.col[i as usize]).collect();
        assert_eq!(corners, [r, r, r, g, g, g, b, r, b, w, w, w]);
        // copies sit on their points, one per point and colour
        let at: Vec<_> = m.idx.iter().map(|&i| m.pos[i as usize]).collect();
        assert_eq!(at[3..9], [[1., 0., 0.], [1., 1., 0.], [0., 1., 0.], [0., 0., 0.], [0., 1., 0.], [1., 1., 0.]]);
        assert_eq!(m.pos.len(), 4 + 3 + 2 + 3);
        let m = finish(m).unwrap();
        assert!([r, g, b, w].iter().all(|c| m.col.contains(c)));
    }

    /// A GLB around `json` and `bin`, padded as the format wants.
    fn glb(json: &str, bin: &[u8]) -> Vec<u8> {
        let mut json = json.to_string();
        while !json.len().is_multiple_of(4) {
            json.push(' ');
        }
        let mut bin = bin.to_vec();
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let mut g = b"glTF".to_vec();
        g.extend(2u32.to_le_bytes());
        g.extend(((12 + 8 + json.len() + 8 + bin.len()) as u32).to_le_bytes());
        g.extend((json.len() as u32).to_le_bytes());
        g.extend(b"JSON");
        g.extend(json.as_bytes());
        g.extend((bin.len() as u32).to_le_bytes());
        g.extend(b"BIN\0");
        g.extend(&bin);
        g
    }

    #[test]
    fn glb_child_scaled_then_parent_moved() {
        let json = r#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],
            "nodes":[{"translation":[0,0,5],"children":[1]},{"mesh":0,"scale":[2,2,2]}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
            "buffers":[{"byteLength":36}],"bufferViews":[{"buffer":0,"byteLength":36}],
            "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}]}"#;
        let bin: Vec<u8> = [0f32, 0., 0., 1., 0., 0., 0., 1., 0.]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let m = gltf(&glb(json, &bin), Path::new(".")).and_then(finish).unwrap();
        assert_eq!(m.pos, [[0., 0., 5.], [2., 0., 5.], [0., 2., 5.]]);
        assert_eq!((m.idx.as_slice(), m.col[0]), (&[0, 1, 2][..], [255; 4]));
    }

    #[test]
    fn glb_quantized_and_meshopt_packed_and_mirrored() {
        // the same triangle as int16 points (KHR_mesh_quantization), packed with meshopt,
        // in a node mirrored in x, so the triangle must come out turned around
        let pts: [[i16; 4]; 3] = [[0, 0, 0, 0], [1, 0, 0, 0], [0, 2, 0, 0]];
        let raw: Vec<u8> = pts.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let packed = meshopt::encoding::encode_vertex_buffer(&pts).unwrap();
        let idx = meshopt::encoding::encode_index_buffer(&[0u32, 1, 2], 3).unwrap();
        let mut bin = packed.clone();
        bin.extend(&idx);
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},"extensionsRequired":["EXT_meshopt_compression","KHR_mesh_quantization"],
            "scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0,"scale":[-1,1,1]}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1}}]}}],
            "buffers":[{{"byteLength":{}}},{{"byteLength":{},"extensions":{{"EXT_meshopt_compression":{{"fallback":true}}}}}}],
            "bufferViews":[
              {{"buffer":1,"byteLength":{},"byteStride":8,"extensions":{{"EXT_meshopt_compression":{{"buffer":0,"byteLength":{},"byteStride":8,"count":3,"mode":"ATTRIBUTES"}}}}}},
              {{"buffer":1,"byteLength":12,"extensions":{{"EXT_meshopt_compression":{{"buffer":0,"byteOffset":{},"byteLength":{},"byteStride":4,"count":3,"mode":"TRIANGLES"}}}}}}],
            "accessors":[{{"bufferView":0,"componentType":5122,"count":3,"type":"VEC3"}},{{"bufferView":1,"componentType":5125,"count":3,"type":"SCALAR"}}]}}"#,
            bin.len(),
            raw.len() + 12,
            raw.len(),
            packed.len(),
            packed.len(),
            idx.len()
        );
        let m = gltf(&glb(&json, &bin), Path::new(".")).and_then(finish).unwrap();
        let tri: Vec<[f32; 3]> = m.idx.iter().map(|&i| m.pos[i as usize]).collect();
        assert_eq!(tri, [[0., 0., 0.], [0., 2., 0.], [-1., 0., 0.]]);
    }

    #[test]
    fn gltf_buffer_in_base64_and_escaped_names() {
        assert_eq!(base64("AAECAw==").unwrap(), [0, 1, 2, 3]);
        assert_eq!(base64("/+8").unwrap(), [0xff, 0xef]);
        assert_eq!(unescape("my%20part%2.bin"), "my part%2.bin");
    }

    #[test]
    fn off_amf_and_3ds() {
        let m = off("OFF\n# square\n4 1 0\n0 0 0\n1 0 0\n1 1 0\n0 1 0\n4 0 1 2 3 255 0 0\n").and_then(finish).unwrap();
        assert_eq!(m.idx.len(), 6);
        let m = amf(br#"<amf unit="inch"><object id="0"><mesh><vertices><vertex><coordinates><x>0</x><y>0</y><z>0</z></coordinates></vertex><vertex><coordinates><x>1</x><y>0</y><z>0</z></coordinates></vertex><vertex><coordinates><x>0</x><y>1</y><z>0</z></coordinates></vertex></vertices><volume><triangle><v1>0</v1><v2>1</v2><v3>2</v3></triangle></volume></mesh></object></amf>"#)
            .and_then(finish)
            .unwrap();
        assert_eq!((m.idx.len(), m.unit), (3, "in"));
        let chunk = |id: u16, body: &[u8]| [&id.to_le_bytes()[..], &(body.len() as u32 + 6).to_le_bytes(), body].concat();
        let pts: Vec<u8> = [3u16.to_le_bytes().to_vec(), [0f32, 0., 0., 1., 0., 0., 0., 1., 0.].iter().flat_map(|v| v.to_le_bytes()).collect()].concat();
        let faces: Vec<u8> = [1u16, 0, 1, 2, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let obj = [b"tri\0".to_vec(), chunk(0x4100, &[chunk(0x4110, &pts), chunk(0x4120, &faces)].concat())].concat();
        let file = chunk(0x4d4d, &chunk(0x3d3d, &chunk(0x4000, &obj)));
        let m = three_ds(&file).and_then(finish).unwrap();
        assert_eq!((m.pos.len(), m.idx.len()), (3, 3));
    }

    #[test]
    fn collada_node_moves_and_turns_its_mesh() {
        let dae_text = r##"<COLLADA><asset><up_axis>Z_UP</up_axis><unit meter="0.001"/></asset>
            <library_geometries><geometry id="g"><mesh>
            <source id="s"><float_array>0 0 0 1 0 0 0 1 0</float_array><technique_common><accessor stride="3"/></technique_common></source>
            <vertices id="v"><input semantic="POSITION" source="#s"/></vertices>
            <triangles count="1"><input semantic="VERTEX" source="#v" offset="0"/><input semantic="NORMAL" source="#s" offset="1"/><p>0 9 1 9 2 9</p></triangles>
            </mesh></geometry></library_geometries>
            <library_visual_scenes><visual_scene id="vs"><node><translate>10 0 0</translate><rotate>0 0 1 90</rotate><instance_geometry url="#g"/></node></visual_scene></library_visual_scenes>
            <scene><instance_visual_scene url="#vs"/></scene></COLLADA>"##;
        let m = dae(dae_text).and_then(finish).unwrap();
        let tri: Vec<[i32; 3]> = m.idx.iter().map(|&i| m.pos[i as usize].map(|x| x.round() as i32)).collect();
        // turned 90° about z first, then moved +10 x
        assert_eq!(tri, [[10, 0, 0], [10, 1, 0], [9, 0, 0]]);
        assert_eq!((m.unit, m.z_up), ("mm", true));
    }

    #[test]
    fn vrml_and_x3d_read_the_same_scene() {
        let wrl = "#VRML V2.0 utf8\nDEF T Transform { translation 10 0 0 children [ Shape { appearance Appearance { material Material { diffuseColor 1 0 0 } }\n\
                   geometry IndexedFaceSet { coord Coordinate { point [ 0 0 0, 1 0 0, 1 1 0, 0 1 0 ] } coordIndex [ 0 1 2 3 -1 ] } } ] }\n\
                   ROUTE A.b TO C.d\nTransform { translation 0 5 0 children USE T }\n";
        let m = vrml(wrl).and_then(finish).unwrap();
        assert_eq!(m.idx.len(), 12, "the shape and its USE copy");
        assert!(m.pos.contains(&[11., 6., 0.]) && m.col.iter().all(|c| *c == [255, 0, 0, 255]));
        let x = r#"<X3D><Scene><Transform translation="10 0 0"><Shape><Appearance><Material diffuseColor="1 0 0"/></Appearance>
                   <IndexedFaceSet coordIndex="0 1 2 3 -1"><Coordinate point="0 0 0, 1 0 0, 1 1 0, 0 1 0"/></IndexedFaceSet></Shape></Transform>
                   <Shape><Box size="2 2 2"/></Shape></Scene></X3D>"#;
        let m = x3d(x).and_then(finish).unwrap();
        assert_eq!(m.idx.len(), 6 + 36);
        assert_eq!((m.min, m.max), ([-1., -1., -1.], [11., 1., 1.]));
    }

    #[test]
    fn crafted_files_fail_cleanly_and_quickly() {
        // a node that is its own child overflowed the stack, which aborts the process
        let json = r#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"children":[0]}]}"#;
        assert!(gltf(&glb(json, &[]), Path::new(".")).err().unwrap().contains("nest too deep"));
        let dae_text = r##"<COLLADA><library_visual_scenes><visual_scene id="vs"><node id="a"><instance_node url="#a"/></node></visual_scene></library_visual_scenes><scene><instance_visual_scene url="#vs"/></scene></COLLADA>"##;
        assert!(dae(dae_text).err().unwrap().contains("nest too deep"));
        // 3MF objects of 10 parts each, 8 levels deep: 10^8 visits from a tiny file
        let ns = r#"xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02""#;
        let objs: String = (0..8)
            .map(|i| format!(r#"<object id="{i}"><components>{}</components></object>"#, format!(r#"<component objectid="{}"/>"#, i + 1).repeat(10)))
            .collect();
        let model = format!(r#"<model {ns}><resources>{objs}<object id="8"/></resources><build><item objectid="0"/></build></model>"#);
        let m = three_mf(zip_3mf(&[("3D/3dmodel.model", model)]), None);
        assert!(m.err().unwrap().contains("too many parts"));
        // a PLY element with no properties read nothing, so its count alone looped for ever
        let m = ply(b"ply\nformat ascii 1.0\nelement vertex 99999999999999\nend_header\n").unwrap();
        assert!(m.pos.is_empty());
        let neg = b"ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n3 0 1 -1\n";
        assert!(ply(neg).err().unwrap().contains("bad PLY index"), "a negative index was read as 0");
        // 2^32 + 1 wrapped to vertex 0
        let o = obj("v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 4294967298\n", Path::new("."));
        assert!(o.err().unwrap().contains("bad face"));
        // a file a model names may be a device that never ends
        assert!(read(Path::new("/dev/zero")).err().unwrap().contains("not a file"));
        let o = obj("mtllib /dev/zero\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", Path::new("."));
        assert_eq!(o.and_then(finish).unwrap().idx.len(), 3);
    }

    #[test]
    fn stl_padded_binary_and_points_that_are_not_numbers() {
        let mut b = b"solid but binary".to_vec();
        b.resize(80, 0);
        b.extend(1u32.to_le_bytes());
        b.extend([0u8; 12]);
        for v in [0f32, 0., 0., 1., 0., 0., 0., 2., 0.] {
            b.extend(v.to_le_bytes());
        }
        b.extend([0u8; 2]);
        let mut padded = b.clone();
        padded.extend([0u8; 16]); // some exporters pad the end
        assert_eq!(stl(&padded).and_then(finish).unwrap().size(), [1., 2., 0.]);
        // one inf made the whole frame NaN, so nothing was drawn
        b[84 + 12..84 + 16].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(stl(&b).and_then(finish).err().unwrap().contains("not a finite number"));
    }

    #[test]
    fn vrml_hex_numbers_are_read() {
        assert_eq!(Vrml::parse_number("0xFF0000"), Ok(16711680.0));
        assert_eq!(Vrml::parse_number("-1.5e1"), Ok(-15.0));
        assert!(Vrml::parse_number("1.2.3").is_err());
    }

    #[test]
    fn mirrored_and_skinned_collada_parts() {
        // a cube, the same cube mirrored, and the cube again through a skin lifted 100 up
        let m = dae(r##"<?xml version="1.0"?><COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1"><asset><unit meter="0.001"/><up_axis>Z_UP</up_axis></asset>
<library_geometries><geometry id="g"><mesh><source id="p"><float_array id="pa" count="24">0 0 0 10 0 0 10 10 0 0 10 0 0 0 10 10 0 10 10 10 10 0 10 10</float_array><technique_common><accessor source="#pa" count="8" stride="3"/></technique_common></source><vertices id="v"><input semantic="POSITION" source="#p"/></vertices><triangles count="12"><input semantic="VERTEX" source="#v" offset="0"/><p>0 2 1 0 3 2 4 5 6 4 6 7 0 1 5 0 5 4 1 2 6 1 6 5 2 3 7 2 7 6 3 0 4 3 4 7</p></triangles></mesh></geometry></library_geometries><library_controllers><controller id="c"><skin source="#g"><bind_shape_matrix>1 0 0 0 0 1 0 0 0 0 1 100 0 0 0 1</bind_shape_matrix></skin></controller></library_controllers>
<library_visual_scenes><visual_scene id="s"><node><instance_geometry url="#g"/></node><node><translate>50 0 0</translate><scale>-1 1 1</scale><instance_geometry url="#g"/></node><node><instance_controller url="#c"/></node></visual_scene></library_visual_scenes><scene><instance_visual_scene url="#s"/></scene></COLLADA>"##).and_then(finish).unwrap();
        let v = m.measure();
        assert_eq!((v.open_edges, v.volume.round()), (0, 3000.0));
        assert_eq!(m.max[2], 110.0);
    }

    #[test]
    fn text_quirks_bom_capitals_strips_and_no_scene() {
        let tri = "facet normal 0 0 0\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\n";
        for head in ["\u{feff}solid x\n", "  solid x\n"] {
            assert_eq!(stl(format!("{head}{tri}endsolid\n").as_bytes()).unwrap().pos.len(), 3);
        }
        assert_eq!(stl(format!("SOLID X\n{}ENDSOLID\n", tri.to_uppercase()).as_bytes()).unwrap().pos.len(), 3);
        let ply = ply(b"ply\nformat ascii 1.0\ncomment \xe9t\xe9\nelement vertex 4\nproperty float x\nproperty float y\nproperty float z\n\
            element tristrips 1\nproperty list int int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n5 0 1 2 3 -1\n").unwrap();
        // both triangles of the strip face the same way
        let z = |t: &[u32]| cross(sub(ply.pos[t[1] as usize], ply.pos[t[0] as usize]), sub(ply.pos[t[2] as usize], ply.pos[t[0] as usize]))[2];
        assert_eq!(ply.idx.len(), 6);
        assert!(z(&ply.idx[..3]) * z(&ply.idx[3..]) > 0.0);
        assert_eq!(gltf(br#"{"asset": {"version": "2.0"}, "buffers": [{"byteLength": 36, "uri": "data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAA"}], "bufferViews": [{"buffer": 0, "byteLength": 36}], "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}], "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}], "nodes": [{"mesh": 0}]}"#, Path::new(".")).unwrap().idx.len(), 3);
        let empty = gltf(br#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{}]}"#, Path::new("."));
        assert!(empty.is_err_and(|e| e.contains("empty scene")));
    }
}
