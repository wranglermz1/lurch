//! Level collision: a swept player hull against triangles, answering the movement code's
//! traces the way the engine's do (Source conventions: a 1/32 skin, endpos = start + f·delta).
//! A hull is an upright capsule as wide as its box: that is what Apex Legends' engine (Respawn's
//! modified Source, here the R5Reloaded build) sweeps, and what its recorded rays carry.
//! Triangles come from memory or from a HAVM `.mesh` file (format in HAVM `src/game/mapmesh.hpp`).

use crate::sim::math::{cross, dot, len, mad, scale, sub, V3};
use crate::sim::zipline::Zipline;
use crate::sim::{HullQuery, Trace, Tracer};
use std::fs::File;
use std::io;

const DIST_EPSILON: f32 = 0.031_25;
const WORLD_ENTITY: u64 = 1;
/// What a hit on the world reports: solid, as the recorded maps' brushes do.
const CONTENTS_SOLID: u32 = 0x1;
const TAG_WALK: u8 = 1;
const COARSE_N: usize = 48;
const HEADER: u64 = 64;

pub type Tri = [V3; 3];

/// Something in the world besides its collision: a box that moves on its own, such as another
/// game's mob, in world coordinates. Rays that test `CONTENTS_MONSTER` hit it; a player's hull
/// does not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Body {
    /// What a trace that hits it reports as its entity; never `WORLD_ENTITY` (1).
    pub id: u64,
    pub mins: V3,
    pub maxs: V3,
}

/// A body's contents (Source's `CONTENTS_MONSTER`).
pub const CONTENTS_MONSTER: u32 = 0x200_0000;

struct Grid {
    cell: f32,
    min: [f32; 2],
    n: [usize; 2],
    /// nx·ny columns, then the oversize bucket, then the end.
    starts: Vec<u32>,
    index_at: u64,
    /// The oversize triangles bucketed again on a coarse grid, as HAVM does at load.
    coarse: Vec<Vec<u32>>,
    coarse_cell: [f32; 2],
}

/// The columns an in-memory world's triangles stand in, so a trace tests only those near it.
/// A triangle wider than `MEM_BIG` columns goes in `big`, which every trace tests.
struct MemGrid {
    min: [f32; 2],
    n: [usize; 2],
    cells: Vec<Vec<u32>>,
    big: Vec<u32>,
}

const MEM_CELL: f32 = 256.0;
const MEM_MAX_N: usize = 512;
const MEM_BIG: usize = 64;

impl MemGrid {
    fn new(tris: &[Tri]) -> Self {
        let (mut min, mut max) = ([f32::MAX; 2], [f32::MIN; 2]);
        for v in tris.iter().flatten() {
            for i in 0..2 {
                min[i] = min[i].min(v[i]);
                max[i] = max[i].max(v[i]);
            }
        }
        let n = [0, 1].map(|i| if min[i] <= max[i] { (((max[i] - min[i]) / MEM_CELL) as usize + 1).min(MEM_MAX_N) } else { 1 });
        let mut g = MemGrid { min, n, cells: vec![Vec::new(); n[0] * n[1]], big: Vec::new() };
        for (k, t) in tris.iter().enumerate() {
            let lo = [0, 1].map(|i| t[0][i].min(t[1][i]).min(t[2][i]));
            let hi = [0, 1].map(|i| t[0][i].max(t[1][i]).max(t[2][i]));
            let (x0, y0, x1, y1) = g.span(lo, hi);
            if (x1 - x0 + 1) * (y1 - y0 + 1) > MEM_BIG {
                g.big.push(k as u32);
                continue;
            }
            for y in y0..=y1 {
                for x in x0..=x1 {
                    g.cells[y * n[0] + x].push(k as u32);
                }
            }
        }
        g
    }

    fn span(&self, lo: [f32; 2], hi: [f32; 2]) -> (usize, usize, usize, usize) {
        let col = |v: f32, i: usize| ((((v - self.min[i]) / MEM_CELL).floor()) as i64).clamp(0, self.n[i] as i64 - 1) as usize;
        (col(lo[0], 0), col(lo[1], 1), col(hi[0], 0), col(hi[1], 1))
    }

    /// The triangles in the columns `lo`–`hi` crosses, each once, in the world's order.
    fn near(&self, lo: V3, hi: V3) -> Vec<u32> {
        let (x0, y0, x1, y1) = self.span([lo[0], lo[1]], [hi[0], hi[1]]);
        let mut out = self.big.clone();
        for y in y0..=y1 {
            for x in x0..=x1 {
                out.extend(&self.cells[y * self.n[0] + x]);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

enum Source {
    Mem(Vec<Tri>, MemGrid),
    // ponytail: one pread per candidate triangle; mmap or a page cache if traces get slow.
    File(File, Grid, Option<Vec<u8>>),
}

pub struct World {
    src: Source,
    pub ziplines: Vec<Zipline>,
    pub bodies: Vec<Body>,
}

impl World {
    pub fn from_tris(tris: Vec<Tri>) -> Self {
        let grid = MemGrid::new(&tris);
        World { src: Source::Mem(tris, grid), ziplines: Vec::new(), bodies: Vec::new() }
    }

    /// A flat floor at height `z`, wide enough for any arena.
    pub fn floor(z: f32) -> Self {
        let r = 65536.0;
        let (a, b, c, d) = ([-r, -r, z], [r, -r, z], [r, r, z], [-r, r, z]);
        World::from_tris(vec![[a, b, c], [a, c, d]])
    }

    pub fn open(path: &str) -> io::Result<Self> {
        let f = File::open(path)?;
        let mut h = [0u8; HEADER as usize];
        read_exact_at(&f, &mut h, 0)?;
        let u = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let fl = |o: usize| f32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        if &h[..8] != b"HAVMMSH\0" || u(8) != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a HAVMMSH v1 mesh"));
        }
        let tri_n = u(12) as u64;
        let n = [u(32) as usize, u(36) as usize];
        let cells = n[0] * n[1] + 2;
        let starts_at = HEADER + tri_n * 36;
        let mut raw = vec![0u8; cells * 4];
        read_exact_at(&f, &mut raw, starts_at)?;
        let starts = raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        let cell = fl(20);
        let mut g = Grid {
            cell,
            min: [fl(24), fl(28)],
            n,
            starts,
            index_at: starts_at + cells as u64 * 4,
            coarse: vec![Vec::new(); COARSE_N * COARSE_N],
            coarse_cell: [cell * n[0] as f32 / COARSE_N as f32, cell * n[1] as f32 / COARSE_N as f32],
        };
        let tags = std::fs::read(format!("{path}.tags")).ok().filter(|t| t.len() as u64 == tri_n);
        let over = g.n[0] * g.n[1];
        for t in read_index(&f, &g, over)? {
            let [a, b, c] = read_tri(&f, t)?;
            let lo = [a[0].min(b[0]).min(c[0]), a[1].min(b[1]).min(c[1])];
            let hi = [a[0].max(b[0]).max(c[0]), a[1].max(b[1]).max(c[1])];
            let (x0, y0, x1, y1) = g.coarse_box(lo, hi);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    g.coarse[y * COARSE_N + x].push(t);
                }
            }
        }
        Ok(World { src: Source::File(f, g, tags), ziplines: Vec::new(), bodies: Vec::new() })
    }

    /// Every triangle that might meet the box `lo`–`hi`; a triangle may come more than once.
    fn candidates(&self, lo: V3, hi: V3, mut each: impl FnMut(&Tri)) {
        match &self.src {
            Source::Mem(tris, grid) => grid
                .near(lo, hi)
                .into_iter()
                .map(|k| &tris[k as usize])
                .filter(|t| (0..3).all(|i| t.iter().any(|v| v[i] >= lo[i]) && t.iter().any(|v| v[i] <= hi[i])))
                .for_each(each),
            Source::File(f, g, tags) => {
                let mut visit = |t: u32| {
                    if tags.as_ref().is_some_and(|tags| tags[t as usize] & TAG_WALK == 0) {
                        return;
                    }
                    if let Ok(tri) = read_tri(f, t) {
                        each(&tri);
                    }
                };
                let col = |v: f32, i: usize| ((v - g.min[i]) / g.cell).floor() as i64;
                let (x0, x1) = (col(lo[0], 0).max(0), col(hi[0], 0).min(g.n[0] as i64 - 1));
                let (y0, y1) = (col(lo[1], 1).max(0), col(hi[1], 1).min(g.n[1] as i64 - 1));
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        for t in read_index(f, g, y as usize * g.n[0] + x as usize).unwrap_or_default() {
                            visit(t);
                        }
                    }
                }
                let (x0, y0, x1, y1) = g.coarse_box([lo[0], lo[1]], [hi[0], hi[1]]);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        g.coarse[y * COARSE_N + x].iter().for_each(|&t| visit(t));
                    }
                }
            }
        }
    }
}

impl Grid {
    fn coarse_box(&self, lo: [f32; 2], hi: [f32; 2]) -> (usize, usize, usize, usize) {
        let c = |v: f32, i: usize| (((v - self.min[i]) / self.coarse_cell[i]).floor() as i64).clamp(0, COARSE_N as i64 - 1) as usize;
        (c(lo[0], 0), c(lo[1], 1), c(hi[0], 0), c(hi[1], 1))
    }
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, at)
}

#[cfg(windows)]
fn read_exact_at(f: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, at)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => (buf, at) = (&mut buf[n..], at + n as u64),
        }
    }
    Ok(())
}

fn read_index(f: &File, g: &Grid, bucket: usize) -> io::Result<Vec<u32>> {
    let (a, b) = (g.starts[bucket] as u64, g.starts[bucket + 1] as u64);
    let mut raw = vec![0u8; (b.saturating_sub(a) * 4) as usize];
    read_exact_at(f, &mut raw, g.index_at + a * 4)?;
    Ok(raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect())
}

fn read_tri(f: &File, t: u32) -> io::Result<Tri> {
    let mut raw = [0u8; 36];
    read_exact_at(f, &mut raw, HEADER + t as u64 * 36)?;
    let v = |k: usize| f32::from_le_bytes(raw[k * 4..k * 4 + 4].try_into().unwrap());
    Ok([[v(0), v(1), v(2)], [v(3), v(4), v(5)], [v(6), v(7), v(8)]])
}

/// The result of one hull sweep against one triangle, as Source's ClipBoxToBrush gives it.
struct Clip {
    fraction: f32,
    normal: V3,
    startsolid: bool,
    allsolid: bool,
}

/// Sweep a box (centre `c`, half extents `e`, moving `d`) against a triangle: a ray or an upright
/// line, which have no width to round, and any box that is not a hull. The planes of
/// their Minkowski sum lie among the separating axes: the box axes, the face normal, and each
/// triangle edge crossed with each box axis.
fn clip(c: V3, e: V3, d: V3, tri: &Tri) -> Option<Clip> {
    let c = sub(c, tri[0]);
    let v = [[0.0; 3], sub(tri[1], tri[0]), sub(tri[2], tri[0])];
    let face = cross(v[1], v[2]);
    if len(face) < 1e-6 {
        return None;
    }
    let edges = [v[1], sub(v[2], v[1]), v[2]];
    let mut axes = vec![[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], scale(face, 1.0 / len(face))];
    for ed in edges {
        for k in 0..3 {
            let mut u = [0.0; 3];
            u[k] = 1.0;
            let a = cross(ed, u);
            let l = len(a);
            if l > 1e-6 {
                axes.push(scale(a, 1.0 / l));
            }
        }
    }
    let end = [c[0] + d[0], c[1] + d[1], c[2] + d[2]];
    let (mut enter, mut leave) = (-1.0f32, 1.0f32);
    let (mut startout, mut getout) = (false, false);
    let mut normal = [0.0; 3];
    for a in axes {
        let r = a[0].abs() * e[0] + a[1].abs() * e[1] + a[2].abs() * e[2];
        let p = v.map(|w| dot(a, w));
        let (lo, hi) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
        for (n, dist) in [(a, hi + r), ([-a[0], -a[1], -a[2]], r - lo)] {
            let d1 = dot(c, n) - dist;
            let d2 = dot(end, n) - dist;
            if d2 > 0.0 {
                getout = true;
            }
            if d1 > 0.0 {
                startout = true;
            }
            if d1 > 0.0 && (d2 >= DIST_EPSILON || d2 >= d1) {
                return None;
            }
            if d1 <= 0.0 && d2 <= 0.0 {
                continue;
            }
            if d1 > d2 {
                let f = (d1 - DIST_EPSILON) / (d1 - d2);
                if f > enter {
                    enter = f;
                    normal = n;
                }
            } else {
                // No skin on the way out: a triangle has no thickness for one to fit in.
                leave = leave.min(d1 / (d1 - d2));
            }
        }
    }
    if !startout {
        return Some(Clip { fraction: if getout { 1.0 } else { 0.0 }, normal, startsolid: true, allsolid: !getout });
    }
    (enter < leave && enter > -1.0).then(|| Clip { fraction: enter.max(0.0), normal, startsolid: false, allsolid: false })
}

/// Sweeps an upright capsule (centre `c`, radius `r`, its axis reaching `h` above and below the
/// centre, moving `d`) against a triangle. The capsule touches the triangle where a ball touches
/// the prism the triangle makes when drawn out by `h` either way: its faces, sides, edges and
/// corners.
fn clip_capsule(c: V3, r: f32, h: f32, d: V3, tri: &Tri) -> Option<Clip> {
    for (i, reach) in [r, r, r + h].into_iter().enumerate() {
        let (lo, hi) = (tri[0][i].min(tri[1][i]).min(tri[2][i]), tri[0][i].max(tri[1][i]).max(tri[2][i]));
        let skin = reach + DIST_EPSILON;
        if hi + skin < c[i].min(c[i] + d[i]) || c[i].max(c[i] + d[i]) < lo - skin {
            return None;
        }
    }
    let c = sub(c, tri[0]);
    let v = [[0.0; 3], sub(tri[1], tri[0]), sub(tri[2], tri[0])];
    let face = cross(v[1], v[2]);
    if len(face) < 1e-6 {
        return None;
    }
    let up = scale(face, 1.0 / len(face));
    let n = if dot(c, up) < 0.0 { scale(up, -1.0) } else { up };
    let dist = r + h * n[2].abs();
    let end = [c[0] + d[0], c[1] + d[1], c[2] + d[2]];
    let (d1, d2) = (dot(c, n) - dist, dot(end, n) - dist);
    if d1 > 0.0 {
        if d2 >= DIST_EPSILON || d2 >= d1 {
            return None;
        }
        let f = (d1 - DIST_EPSILON) / (d1 - d2);
        let at = mad(c, d, f.max(0.0));
        // The end that leans into the face touches it first; against an upright one both do.
        let touches = |end: f32| end * n[2] <= 0.0 && inside(sub([at[0], at[1], at[2] + end], scale(n, r)), &v, up);
        if touches(-h) || touches(h) {
            return (f > -1.0).then(|| Clip { fraction: f.max(0.0), normal: n, startsolid: false, allsolid: false });
        }
    }

    let wide = |a: V3| a.map(f64::from);
    let (c, d, v, r, h, skin) = (wide(c), wide(d), v.map(wide), r as f64, h as f64, DIST_EPSILON as f64);
    let (gap, away) = apart(c, h, &v);
    if gap <= r {
        let out = apart(along(c, d, 1.0), h, &v).0 > r;
        return Some(Clip { fraction: if out { 1.0 } else { 0.0 }, normal: [0.0; 3], startsolid: true, allsolid: !out });
    }
    // A hull at rest is a rounding error either side of the skin, where the solves below could
    // each take it for one already through.
    if gap < r + skin + 1e-5 {
        let closing = -dot64(away, d);
        let f = (gap - r - skin) / closing;
        return (0.0 < closing && -1.0 < f && f <= 1.0).then(|| Clip { fraction: f.max(0.0) as f32, normal: away.map(|x| x as f32), startsolid: false, allsolid: false });
    }

    let (mut best, mut normal) = (1.0f64, None);
    let mut hit = |f: f64, n: [f64; 3]| {
        if f <= best && (f < best || normal.is_none()) {
            (best, normal) = (f, Some(n));
        }
    };
    let reach = r + skin;
    for i in 0..3 {
        let (a, b) = (v[i], v[(i + 1) % 3]);
        let e = sub64(b, a);
        let flat = e[0] * e[0] + e[1] * e[1];
        if flat > 1e-12 {
            let l = flat.sqrt();
            let side = [e[1] / l, -e[0] / l, 0.0];
            let from = dot64(sub64(c, a), side);
            let side = if from < 0.0 { side.map(|x| -x) } else { side };
            let closing = -dot64(side, d);
            let f = (from.abs() - reach) / closing;
            if 0.0 < closing && 0.0 <= f {
                let p = sub64(along(c, d, f), a);
                let u = (p[0] * e[0] + p[1] * e[1]) / flat;
                if (0.0..=1.0).contains(&u) && (p[2] - u * e[2]).abs() <= h {
                    hit(f, side);
                }
            }
        }
        for z in [-h, h] {
            let p = [a[0], a[1], a[2] + z];
            if let Some((f, n)) = enter_rod(c, d, reach, p, e) {
                hit(f, n);
            }
            if let Some((f, n)) = enter_ball(c, d, reach, p) {
                hit(f, n);
            }
        }
        if let Some((f, n)) = enter_rod(c, d, reach, [a[0], a[1], a[2] - h], [0.0, 0.0, 2.0 * h]) {
            hit(f, n);
        }
    }
    normal.map(|n| Clip { fraction: best as f32, normal: n.map(|x| x as f32), startsolid: false, allsolid: false })
}

/// Whether `p`, on the plane of triangle `v` with normal `n`, is within the triangle.
fn inside(p: V3, v: &Tri, n: V3) -> bool {
    (0..3).all(|i| 0.0 <= dot(cross(sub(v[(i + 1) % 3], v[i]), sub(p, v[i])), n))
}

type V64 = [f64; 3];

fn dot64(a: V64, b: V64) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub64(a: V64, b: V64) -> V64 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn along(p: V64, d: V64, f: f64) -> V64 {
    [p[0] + d[0] * f, p[1] + d[1] * f, p[2] + d[2] * f]
}

/// When a point moving `d` from `c` comes within `r` of `p`, and the way out from `p` there.
fn enter_ball(c: V64, d: V64, r: f64, p: V64) -> Option<(f64, V64)> {
    let w = sub64(c, p);
    let f = first_root(dot64(d, d), dot64(w, d), dot64(w, w) - r * r)?;
    Some((f, along(w, d, f).map(|x| x / r)))
}

/// The same for the side of a rod of radius `r` from `p` to `p + e`, without its ends.
fn enter_rod(c: V64, d: V64, r: f64, p: V64, e: V64) -> Option<(f64, V64)> {
    let ee = dot64(e, e);
    if ee < 1e-12 {
        return None;
    }
    let w = sub64(c, p);
    let (wu, du) = (dot64(w, e) / ee, dot64(d, e) / ee);
    let (w1, d1) = (along(w, e, -wu), along(d, e, -du));
    let f = first_root(dot64(d1, d1), dot64(w1, d1), dot64(w1, w1) - r * r)?;
    (0.0..=1.0).contains(&(wu + du * f)).then(|| (f, along(w1, d1, f).map(|x| x / r)))
}

/// The lesser root of `a f² + 2 b f + c` in 0–1, approached from outside.
fn first_root(a: f64, b: f64, c: f64) -> Option<f64> {
    let disc = b * b - a * c;
    if a < 1e-18 || 0.0 <= b || disc < 0.0 || c < 0.0 {
        return None;
    }
    Some(c / (disc.sqrt() - b)).filter(|&f| f <= 1.0)
}

/// How far the upright segment reaching `h` either side of `c` is from triangle `v`, and the
/// way from the triangle to it.
fn apart(c: V64, h: f64, v: &[V64; 3]) -> (f64, V64) {
    let mut best = (f64::MAX, [0.0; 3]);
    let mut keep = |w: V64| {
        let l = dot64(w, w);
        if l < best.0 {
            best = (l, w);
        }
    };
    let (e1, e2) = (sub64(v[1], v[0]), sub64(v[2], v[0]));
    let n = [e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2], e1[0] * e2[1] - e1[1] * e2[0]];
    let nn = dot64(n, n);
    let over = |p: V64| {
        (0..3).all(|i| {
            let (e, w) = (sub64(v[(i + 1) % 3], v[i]), sub64(p, v[i]));
            0.0 <= dot64([e[1] * w[2] - e[2] * w[1], e[2] * w[0] - e[0] * w[2], e[0] * w[1] - e[1] * w[0]], n)
        })
    };
    let ends = [-h, h].map(|z| [c[0], c[1], c[2] + z]);
    let off = ends.map(|p| dot64(sub64(p, v[0]), n) / nn);
    if off[0] * off[1] < 0.0 && over(along(ends[0], sub64(ends[1], ends[0]), off[0] / (off[0] - off[1]))) {
        return (0.0, [0.0; 3]);
    }
    for (p, k) in ends.into_iter().zip(off) {
        if over(p) {
            keep(n.map(|x| x * k));
        }
    }
    for i in 0..3 {
        let (a, e) = (v[i], sub64(v[(i + 1) % 3], v[i]));
        let (w, flat) = (sub64(c, a), e[0] * e[0] + e[1] * e[1]);
        let level = if flat > 1e-12 { ((w[0] * e[0] + w[1] * e[1]) / flat).clamp(0.0, 1.0) } else { (w[2] / e[2]).clamp(0.0, 1.0) };
        let ee = dot64(e, e);
        let nearest = |u: f64| {
            let q = along(a, e, u);
            let z = (q[2] - c[2]).clamp(-h, h);
            sub64([c[0], c[1], c[2] + z], q)
        };
        keep(nearest(level));
        for p in ends {
            keep(nearest((dot64(sub64(p, a), e) / ee).clamp(0.0, 1.0)));
        }
    }
    let l = best.0.sqrt();
    (l, if 0.0 < l { best.1.map(|x| x / l) } else { [0.0; 3] })
}

impl Tracer for World {
    fn ziplines(&self) -> &[Zipline] {
        &self.ziplines
    }

    fn bodies(&self) -> &[Body] {
        &self.bodies
    }

    fn hull(&mut self, q: &HullQuery) -> Trace {
        let e: V3 = std::array::from_fn(|i| (q.maxs[i] - q.mins[i]) * 0.5);
        let c: V3 = std::array::from_fn(|i| q.start[i] + (q.mins[i] + q.maxs[i]) * 0.5);
        let d = sub(q.end, q.start);
        let lo: V3 = std::array::from_fn(|i| q.start[i].min(q.end[i]) + q.mins[i] - 1.0);
        let hi: V3 = std::array::from_fn(|i| q.start[i].max(q.end[i]) + q.maxs[i] + 1.0);
        let hull = 0.0 < e[0] && e[0] == e[1] && e[0] <= e[2];
        let mut t = Trace { start: q.start, fraction: 1.0, ..Default::default() };
        self.candidates(lo, hi, |tri| {
            let k = if hull { clip_capsule(c, e[0], e[2] - e[0], d, tri) } else { clip(c, e, d, tri) };
            let Some(k) = k else { return };
            t.startsolid |= k.startsolid;
            t.allsolid |= k.allsolid;
            if k.allsolid {
                t.fraction = 0.0;
            } else if !k.startsolid && k.fraction < t.fraction {
                t.fraction = k.fraction;
                t.normal = k.normal;
                t.entity = WORLD_ENTITY;
                t.contents = CONTENTS_SOLID;
            }
        });
        if t.startsolid {
            t.entity = WORLD_ENTITY;
            t.contents = CONTENTS_SOLID;
        }
        if q.mins == [0.0; 3] && q.maxs == [0.0; 3] && q.mask & CONTENTS_MONSTER != 0 && !t.startsolid {
            for b in &self.bodies {
                if let Some((f, n)) = ray_box(q.start, d, b.mins, b.maxs).filter(|&(f, _)| f < t.fraction) {
                    (t.fraction, t.normal, t.entity, t.contents) = (f, n, b.id, CONTENTS_MONSTER);
                }
            }
        }
        t.endpos = mad(q.start, d, t.fraction);
        t
    }
}

/// Where a ray from `start` along `d` enters a box, as a fraction of `d`, and the face's
/// normal; none when it starts inside or misses.
pub fn ray_box(start: V3, d: V3, lo: V3, hi: V3) -> Option<(f32, V3)> {
    let (mut enter, mut leave, mut normal) = (f32::NEG_INFINITY, 1.0f32, [0.0; 3]);
    for i in 0..3 {
        if d[i] == 0.0 {
            if start[i] < lo[i] || hi[i] < start[i] {
                return None;
            }
            continue;
        }
        let (a, b) = ((lo[i] - start[i]) / d[i], (hi[i] - start[i]) / d[i]);
        let (near, far) = if a < b { (a, b) } else { (b, a) };
        if enter < near {
            enter = near;
            normal = [0.0; 3];
            normal[i] = -d[i].signum();
        }
        leave = leave.min(far);
    }
    (0.0 <= enter && enter <= leave).then_some((enter, normal))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grid hands a trace the same triangles, in the same order, as testing every one.
    #[test]
    fn the_grid_keeps_every_triangle_a_trace_would_test() {
        let mut tris = crate::testmap::build().tris;
        let mut s = 0x9e37_79b9u32;
        let mut next = |r: f32| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 8) as f32 / (1u32 << 24) as f32 * 2.0 * r - r
        };
        for _ in 0..3000 {
            let a = [next(8000.0), next(8000.0), next(500.0)];
            tris.push([a, [a[0] + next(300.0), a[1] + next(300.0), a[2] + next(300.0)], [a[0] + next(300.0), a[1] + next(300.0), a[2]]]);
        }
        let grid = MemGrid::new(&tris);
        let overlaps = |t: &Tri, lo: V3, hi: V3| (0..3).all(|i| t.iter().any(|v| v[i] >= lo[i]) && t.iter().any(|v| v[i] <= hi[i]));
        for _ in 0..5000 {
            let c = [next(9000.0), next(9000.0), next(600.0)];
            let r = [next(400.0).abs() + 1.0, next(400.0).abs() + 1.0, next(100.0).abs() + 1.0];
            let (lo, hi) = (std::array::from_fn(|i| c[i] - r[i]), std::array::from_fn(|i| c[i] + r[i]));
            let all: Vec<usize> = (0..tris.len()).filter(|&k| overlaps(&tris[k], lo, hi)).collect();
            let near: Vec<usize> = grid.near(lo, hi).into_iter().map(|k| k as usize).filter(|&k| overlaps(&tris[k], lo, hi)).collect();
            assert_eq!(near, all, "box {lo:?} {hi:?}");
        }
    }

    /// Walks random sweeps in small steps: a capsule never gets into the triangle, and stops
    /// only where it is a skin away.
    #[test]
    fn a_swept_capsule_stops_a_skin_from_the_triangle() {
        let mut s = 0x1234_5679u32;
        let mut next = |r: f32| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 8) as f32 / (1u32 << 24) as f32 * 2.0 * r - r
        };
        let (mut hits, mut misses) = (0, 0);
        for k in 0..20_000 {
            let mut tri: Tri = std::array::from_fn(|_| [next(100.0), next(100.0), next(60.0)]);
            match k % 4 {
                0 => tri.iter_mut().for_each(|v| v[2] = 10.0),
                1 => tri.iter_mut().for_each(|v| v[0] = 5.0),
                _ => {}
            }
            let c = [next(80.0), next(80.0), next(100.0)];
            let d = [next(60.0), next(60.0), if k % 3 == 0 { 0.0 } else { next(60.0) }];
            let h = if k % 5 == 0 { 0.0 } else { 20.0 };
            let gap = |f: f32| {
                let at = mad(c, d, f);
                apart(sub(at, tri[0]).map(f64::from), h as f64, &tri.map(|v| sub(v, tri[0]).map(f64::from))).0 - 16.0
            };
            let got = clip_capsule(c, 16.0, h, d, &tri);
            if gap(0.0) <= 0.0 {
                assert!(got.is_none_or(|g| g.startsolid), "case {k}");
                continue;
            }
            let end = got.as_ref().map_or(1.0, |g| g.fraction);
            let least = (0..=200).map(|i| gap(end * i as f32 / 200.0)).fold(f64::MAX, f64::min);
            assert!(0.02 < least.min(gap(0.0)) || gap(0.0) < 0.032, "case {k}: {least} from {tri:?}, {c:?} + {d:?}, axis {h}, stopped at {end}");
            match got {
                Some(g) if 0.0 < g.fraction => {
                    hits += 1;
                    assert!((gap(end) - DIST_EPSILON as f64).abs() < 1e-3, "case {k}: stopped {} away", gap(end));
                }
                _ => misses += 1,
            }
        }
        assert!(1000 < hits && 1000 < misses, "{hits} hits, {misses} misses");
    }
}
