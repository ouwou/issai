//! Lays out a folder's contents as nested rectangles sized by what they take, and paints them
//! with cushion shading, which shows the nesting without any borders.

use crate::space::{Measure, Node};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    fn width(&self) -> f64 {
        self.x1 - self.x0
    }

    fn height(&self) -> f64 {
        self.y1 - self.y0
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    /// The pixels it covers. Neighbours share an edge, and rounding both the same way gives
    /// every pixel to exactly one of them.
    pub fn pixels(&self) -> (i32, i32, i32, i32) {
        (self.x0.round() as i32, self.y0.round() as i32, self.x1.round() as i32, self.y1.round() as i32)
    }
}

const NONE: u32 = u32::MAX;
/// How high the cushion of the outermost rectangle is, and how much lower each level within.
const HEIGHT: f64 = 0.3;
const FALLOFF: f64 = 0.8;
/// Light from the top left, and how much of it is everywhere.
const LIGHT: [f64; 3] = [-0.09759, -0.19518, 0.97590];
const AMBIENT: f64 = 0.74;
const DIFFUSE: f64 = 1.0 - AMBIENT;
/// Smallest leaf, in pixels, with a line between it and the next.
const APART: usize = 7;

/// Where each node of a map goes, in the order of the nodes.
#[derive(Default)]
pub struct Layout {
    pub rects: Vec<Rect>,
    /// Each node's parent, `NONE` for the first.
    pub parents: Vec<u32>,
    pub depths: Vec<u32>,
    pub leaves: Vec<bool>,
    /// Shading of each node's cushion: x², y², x and y coefficients.
    surfaces: Vec<[f64; 4]>,
}

impl Layout {
    pub fn new(nodes: &[Node], measure: Measure, width: f64, height: f64) -> Self {
        let n = nodes.len();
        let mut l = Layout {
            rects: vec![Rect::default(); n],
            parents: vec![NONE; n],
            depths: vec![0; n],
            leaves: vec![true; n],
            surfaces: vec![[0.0; 4]; n],
        };
        if n == 0 || width <= 0.0 || height <= 0.0 {
            return l;
        }
        // Children from the order: each node is followed by its children's subtrees. Counts that
        // promise more than there is are cut short.
        let mut kids: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut open: Vec<(u32, u32)> = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            while open.last().is_some_and(|o| o.1 == 0) {
                open.pop();
            }
            if let Some(top) = open.last_mut() {
                top.1 -= 1;
                l.parents[i] = top.0;
                kids[top.0 as usize].push(i as u32);
            } else if i > 0 {
                // A second root: not part of the map.
                break;
            }
            if node.children > 0 {
                open.push((i as u32, node.children));
            }
        }
        l.rects[0] = Rect { x0: 0.0, y0: 0.0, x1: width, y1: height };
        ridge(&mut l.surfaces[0], &l.rects[0], HEIGHT);
        let mut values = Vec::new();
        let mut placed = Vec::new();
        for (i, mut order) in kids.into_iter().enumerate() {
            if order.is_empty() {
                continue;
            }
            l.leaves[i] = false;
            order.sort_by(|&a, &b| measure.of(&nodes[b as usize].sum).cmp(&measure.of(&nodes[a as usize].sum)));
            values.clear();
            values.extend(order.iter().map(|&k| measure.of(&nodes[k as usize].sum) as f64));
            placed.clear();
            squarify(&values, l.rects[i], &mut placed);
            let depth = l.depths[i] + 1;
            let h = HEIGHT * FALLOFF.powi(depth as i32);
            for (&k, &r) in order.iter().zip(&placed) {
                let k = k as usize;
                l.rects[k] = r;
                l.depths[k] = depth;
                l.surfaces[k] = l.surfaces[i];
                ridge(&mut l.surfaces[k], &r, h);
            }
        }
        l
    }

    /// The deepest node at a point.
    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        // In this order, the nodes holding a point form a chain, the deepest last.
        let mut found = None;
        let mut at = 0;
        while at < self.rects.len() {
            if self.rects[at].contains(x, y) && (at == 0 || found == Some(self.parents[at] as usize)) {
                found = Some(at);
            }
            at += 1;
        }
        found
    }

    /// Paints every leaf in its colour into a `width` by `height` picture of 0x00RRGGBB pixels.
    /// `between` is how bright the lines between them are.
    pub fn paint(&self, colors: &[[u8; 3]], between: u8, width: usize, height: usize, pixels: &mut [u32]) {
        pixels.fill(0x00_20_20_20);
        for (i, rect) in self.rects.iter().enumerate() {
            if !self.leaves[i] {
                continue;
            }
            let (x0, y0, x1, y1) = rect.pixels();
            let (x0, x1) = (x0.clamp(0, width as i32) as usize, x1.clamp(0, width as i32) as usize);
            let (y0, y1) = (y0.clamp(0, height as i32) as usize, y1.clamp(0, height as i32) as usize);
            let s = self.surfaces[i];
            let has_lines = x1 - x0.min(x1) >= APART && y1 - y0.min(y1) >= APART;
            let [r, g, b] = colors.get(i).copied().unwrap_or([128, 128, 128]).map(|c| c as f64);
            for y in y0..y1 {
                let ny = -(2.0 * s[1] * (y as f64 + 0.5) + s[3]);
                let row = &mut pixels[y * width..(y + 1) * width];
                for (x, pixel) in row.iter_mut().enumerate().take(x1).skip(x0) {
                    let nx = -(2.0 * s[0] * (x as f64 + 0.5) + s[2]);
                    let cos = (nx * LIGHT[0] + ny * LIGHT[1] + LIGHT[2]) / (nx * nx + ny * ny + 1.0).sqrt();
                    let light = AMBIENT + DIFFUSE * cos.max(0.0);
                    let is_line = has_lines && (x + 1 == x1 || y + 1 == y1);
                    let c = |v: f64| {
                        let v = (v * light * 1.06).min(255.0);
                        (if is_line { (v + between as f64 * 2.0) / 3.0 } else { v }) as u32
                    };
                    *pixel = c(r) << 16 | c(g) << 8 | c(b);
                }
            }
        }
    }
}

/// Adds a ridge over `r` to a cushion: a parabola across each direction.
fn ridge(s: &mut [f64; 4], r: &Rect, h: f64) {
    let h4 = 4.0 * h;
    if r.width() > 0.0 {
        let f = h4 / r.width();
        s[2] += f * (r.x1 + r.x0);
        s[0] -= f;
    }
    if r.height() > 0.0 {
        let f = h4 / r.height();
        s[3] += f * (r.y1 + r.y0);
        s[1] -= f;
    }
}

/// Splits `rect` into one rectangle per value, in order, each with an area in proportion to its
/// value, keeping them as square as it can (Bruls, Huizing and van Wijk's squarified layout).
/// `values` should be in descending order.
fn squarify(values: &[f64], rect: Rect, out: &mut Vec<Rect>) {
    let total: f64 = values.iter().sum();
    if total <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        out.extend(values.iter().map(|_| Rect { x1: rect.x0, y1: rect.y0, ..rect }));
        return;
    }
    let mut rest = rect;
    let mut remaining = total;
    let mut i = 0;
    while i < values.len() {
        let (w, h) = (rest.width(), rest.height());
        let short = w.min(h);
        if remaining <= 0.0 || short <= 0.0 {
            out.extend(values[i..].iter().map(|_| Rect { x1: rest.x0, y1: rest.y0, ..rest }));
            return;
        }
        let scale = w * h / remaining;
        // Grow the row while that makes its worst aspect ratio no worse.
        let (mut sum, mut worst, mut j) = (0.0, f64::INFINITY, i);
        let (mut most, mut least) = (0.0f64, f64::INFINITY);
        while j < values.len() {
            let area = values[j] * scale;
            let (s, hi, lo) = (sum + area, most.max(area), least.min(area));
            let ratio = if lo <= 0.0 {
                f64::INFINITY
            } else {
                (short * short * hi / (s * s)).max(s * s / (short * short * lo))
            };
            if j > i && ratio > worst {
                break;
            }
            (sum, worst, most, least) = (s, ratio, hi, lo);
            j += 1;
        }
        let row_value: f64 = values[i..j].iter().sum();
        // The last row takes all that is left, so that rounding leaves no gap.
        let thickness = if j == values.len() { if w >= h { w } else { h } } else { sum / short };
        let mut along = 0.0;
        for (k, &v) in values[i..j].iter().enumerate() {
            let part = if row_value > 0.0 { v / row_value } else { 0.0 };
            let end = if k + 1 == j - i { short } else { along + part * short };
            out.push(if w >= h {
                Rect { x0: rest.x0, x1: rest.x0 + thickness, y0: rest.y0 + along, y1: rest.y0 + end }
            } else {
                Rect { x0: rest.x0 + along, x1: rest.x0 + end, y0: rest.y0, y1: rest.y0 + thickness }
            });
            along = end;
        }
        if w >= h {
            rest.x0 = (rest.x0 + thickness).min(rest.x1);
        } else {
            rest.y0 = (rest.y0 + thickness).min(rest.y1);
        }
        remaining -= row_value;
        i = j;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::{NodeKind, Sum};

    fn node(kind: NodeKind, size: u64, children: u32) -> Node {
        Node { kind, name: Vec::new(), sum: Sum { size, ..Default::default() }, children }
    }

    #[test]
    fn squares_fill_the_area_in_proportion() {
        let values = [500.0, 250.0, 125.0, 60.0, 40.0, 20.0, 5.0];
        let mut out = Vec::new();
        let rect = Rect { x0: 10.0, y0: 20.0, x1: 410.0, y1: 220.0 };
        squarify(&values, rect, &mut out);
        assert_eq!(out.len(), values.len());
        let total: f64 = values.iter().sum();
        for (r, v) in out.iter().zip(values) {
            let area = r.width() * r.height();
            assert!((area - v / total * 80_000.0).abs() < 1e-6, "{r:?} for {v}");
            assert!(r.x0 >= 10.0 && r.y0 >= 20.0 && r.x1 <= 410.0 + 1e-9 && r.y1 <= 220.0 + 1e-9);
            let ratio = (r.width() / r.height()).max(r.height() / r.width());
            assert!(ratio < 6.0, "{r:?}");
        }
        // Nothing overlaps.
        for (i, a) in out.iter().enumerate() {
            for b in &out[i + 1..] {
                let overlap = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0) * (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
                assert!(overlap < 1e-6, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn survives_nothing_and_zero() {
        let mut out = Vec::new();
        squarify(&[0.0, 0.0], Rect { x1: 10.0, y1: 10.0, ..Default::default() }, &mut out);
        assert_eq!(out.len(), 2);
        out.clear();
        squarify(&[5.0, 0.0, 0.0], Rect { x1: 10.0, y1: 10.0, ..Default::default() }, &mut out);
        assert_eq!(out.len(), 3);
        assert!((out[0].width() * out[0].height() - 100.0).abs() < 1e-9);
        assert!(Layout::new(&[], Measure::Size, 100.0, 100.0).rects.is_empty());
        let lone = [node(NodeKind::Folder, 0, 0)];
        assert_eq!(Layout::new(&lone, Measure::Size, 0.0, 10.0).rects.len(), 1);
    }

    #[test]
    fn nests_and_finds_what_is_under_the_mouse() {
        // root: a (folder: x, y), z, rest
        let nodes = [
            node(NodeKind::Folder, 100, 3),
            node(NodeKind::Folder, 60, 2),
            node(NodeKind::File, 40, 0),
            node(NodeKind::File, 20, 0),
            node(NodeKind::File, 30, 0),
            node(NodeKind::Rest, 10, 0),
        ];
        let l = Layout::new(&nodes, Measure::Size, 200.0, 100.0);
        assert_eq!(l.parents, [NONE, 0, 1, 1, 0, 0]);
        assert_eq!(l.depths, [0, 1, 2, 2, 1, 1]);
        assert_eq!(l.leaves, [false, false, true, true, true, true]);
        let area = |i: usize| l.rects[i].width() * l.rects[i].height();
        assert!((area(1) - 12_000.0).abs() < 1e-6 && (area(2) - 8_000.0).abs() < 1e-6);
        for i in 2..6 {
            let r = l.rects[i];
            assert_eq!(l.hit((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0), Some(i));
        }
        assert_eq!(l.hit(-1.0, 5.0), None);
        let mut pixels = vec![0u32; 200 * 100];
        l.paint(&[[200, 100, 50]; 6], 255, 200, 100, &mut pixels);
        assert!(pixels.iter().all(|&p| p != 0x00_20_20_20), "every pixel belongs to a leaf");
        // Cushions: brighter towards the top left of a rectangle than at its bottom right.
        let r = l.rects[2];
        let (x0, y0, x1, y1) = r.pixels();
        let at = |x: i32, y: i32| pixels[y as usize * 200 + x as usize] >> 16 & 0xFF;
        assert!(at(x0 + 2, y0 + 2) > at(x1 - 2, y1 - 2));
    }

    #[test]
    fn copes_with_wrong_counts() {
        // Promises three children but has one, then claims a second root.
        let nodes = [node(NodeKind::Folder, 10, 3), node(NodeKind::File, 10, 0)];
        assert_eq!(Layout::new(&nodes, Measure::Size, 10.0, 10.0).parents, [NONE, 0]);
        let two_roots = [node(NodeKind::File, 10, 0), node(NodeKind::File, 10, 0)];
        let l = Layout::new(&two_roots, Measure::Size, 10.0, 10.0);
        assert_eq!(l.parents, [NONE, NONE]);
        assert_eq!(l.hit(5.0, 5.0), Some(0));
    }
}
