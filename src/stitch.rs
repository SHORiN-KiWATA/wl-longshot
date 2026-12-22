//! Finds how far the content moved between captured frames and grows one tall
//! image from them.
//!
//! A frame can mix content that scrolls with content that does not: the
//! wallpaper behind a translucent window, sticky headers, side bars. Comparing
//! whole frames lets the still part vote for "nothing moved", so only pixels
//! that changed since a reference frame are asked which offset explains them.
//! A coarse search over all offsets proposes candidates, pixels decide between
//! them, and a frame without a clear winner is skipped rather than guessed.

use image::{ImageBuffer, Rgba};
use std::ops::{Range, RangeInclusive};

pub type Image = ImageBuffer<Rgba<u8>, Vec<u8>>;

/// Rows are processed in fixed blocks, which compile to vector instructions.
const BLOCK: usize = 64;
type Block = [u8; BLOCK];

/// Rows the coarse search compares per offset, at most: against the reference
/// frame and against the whole stitched image.
const COARSE_ROWS: usize = 256;
const LOOKUP_ROWS: usize = 96;
/// Offsets the coarse search hands over for verification.
const CANDIDATES: usize = 12;
/// Height of a verification tile; it is one block wide.
const TILE_ROWS: usize = 16;
/// Edge energy above which a tile counts no further, so that a video or a
/// picture cannot outvote the text around it.
const TILE_CAP: u32 = 2_500;
/// Edge energy a match needs. A few words of faint text pass.
const MIN_EVIDENCE: u32 = 3_000;
/// Share of the moved detail an accepted offset may leave unexplained. High,
/// because a wallpaper behind the text and pictures that load late add to it.
const MAX_UNEXPLAINED: f32 = 0.85;
/// How much more any other offset has to leave unexplained: with a full and,
/// in addition, with a vanishing overlap. Unrelated views have no such winner.
const MIN_LEAD: f32 = 0.12;
const EXTRA_LEAD: f32 = 0.15;
/// Below this share, only repeating content makes several offsets fit.
const EXACT: f32 = 0.2;
/// Edge steps from this size on belong to text and lines rather than texture.
const DISTINCT_STEP: u8 = 24;
/// Support for "it scrolled" over "it stayed", from -1 to 1. Scrolling over a
/// wallpaper stays above 0.3, a highlight that moves is close to -1.
const MIN_SUPPORT: f32 = -0.3;
const CLEAR_SUPPORT: f32 = 0.6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StitchStatus {
    FirstFrame,
    Appended,
    /// The view is within the stitched image.
    NoProgress,
    /// The frame is the same as the last one.
    Unchanged,
    NoMatch,
}

#[derive(Clone, Copy, Debug)]
pub struct StitchResult {
    pub status: StitchStatus,
    pub added: u32,
    pub edge: Option<Edge>,
    /// Row of the stitched image where the frame starts.
    pub position: i32,
    pub frame_len: u32,
}

impl StitchResult {
    pub fn accepted(self) -> bool {
        matches!(
            self.status,
            StitchStatus::FirstFrame | StitchStatus::Appended
        )
    }
}

#[derive(Debug, Default)]
pub struct Stitcher {
    full: Option<Image>,
    /// Coarse edge map of `full`, one block per row.
    full_cells: Vec<Block>,
    /// The frame that new ones are compared with, and its row in `full`.
    reference: Option<(Edges, i32)>,
    last_pixels: Vec<u8>,
    /// Where the last frame was found and how far that was from the one before.
    position: i32,
    step: i32,
    frames: usize,
    accepted: usize,
}

impl Stitcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn image(&self) -> Option<&Image> {
        self.full.as_ref()
    }

    pub fn into_image(self) -> Option<Image> {
        self.full
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn accepted(&self) -> usize {
        self.accepted
    }

    /// Adds the next frame of a recording: the same region of the screen every time.
    pub fn push_frame(&mut self, frame: Image) -> StitchResult {
        self.frames += 1;
        let Some(full) = &self.full else {
            return self.start(frame);
        };
        if full.width() != frame.width() {
            return self.skipped(&frame, StitchStatus::NoMatch);
        }
        if self.last_pixels == *frame.as_raw() {
            return self.skipped(&frame, StitchStatus::Unchanged);
        }
        let edges = Edges::new(&frame);
        let result = self.follow(&frame, edges);
        self.last_pixels = frame.into_raw();
        result
    }

    /// Adds a separately selected region, which may sit anywhere on the screen
    /// and have any height.
    pub fn push_selection(&mut self, frame: Image) -> StitchResult {
        self.frames += 1;
        if self.full.is_none() {
            return self.start(frame);
        }
        let (frame, edges) = self.fit_width(frame);
        self.locate(&frame, edges)
    }

    /// Adds a region below the image without looking for an overlap.
    pub fn append_whole(&mut self, frame: Image) -> StitchResult {
        self.frames += 1;
        if self.full.is_none() {
            return self.start(frame);
        }
        self.accepted += 1;
        let (frame, edges) = self.fit_width(frame);
        let end = self.height();
        self.write_rows(&frame, &edges, 0..edges.height, end);
        self.position = end as i32;
        self.reference = None;
        StitchResult {
            added: frame.height(),
            edge: Some(Edge::End),
            ..self.skipped(&frame, StitchStatus::Appended)
        }
    }

    fn height(&self) -> usize {
        self.full.as_ref().map_or(0, |full| full.height() as usize)
    }

    fn start(&mut self, frame: Image) -> StitchResult {
        let edges = Edges::new(&frame);
        let result = StitchResult {
            status: StitchStatus::FirstFrame,
            added: frame.height(),
            edge: None,
            position: 0,
            frame_len: frame.height(),
        };
        self.full_cells = edges.cells.clone();
        self.reference = Some((edges, 0));
        self.last_pixels = frame.as_raw().clone();
        self.full = Some(frame);
        self.accepted += 1;
        result
    }

    fn skipped(&self, frame: &Image, status: StitchStatus) -> StitchResult {
        StitchResult {
            status,
            added: 0,
            edge: None,
            position: self.position,
            frame_len: frame.height(),
        }
    }

    /// Places a frame relative to the reference frame.
    fn follow(&mut self, frame: &Image, edges: Edges) -> StitchResult {
        let Some((reference, reference_position)) = self
            .reference
            .as_ref()
            .filter(|(reference, _)| reference.height == edges.height)
        else {
            return self.locate(frame, edges);
        };
        let change = Change::new(&edges, reference);
        let predicted = self.position + self.step - reference_position;
        match change.find_offset(predicted) {
            _ if change.moved == 0 => {
                self.step = reference_position - self.position;
                self.position = *reference_position;
                self.skipped(frame, StitchStatus::NoProgress)
            }
            Some(found) if change.is_scrolled(&found) => {
                let mut position = reference_position + found.offset;
                if self.at_edge(position, edges.height)
                    && !self.at_edge(self.position, edges.height)
                {
                    // Back from within the image, where offsets of fractional
                    // scrolling were rounded many times.
                    position = Lookup::new(self, &edges, change.changed)
                        .and_then(|lookup| lookup.align(position))
                        .unwrap_or(position);
                }
                self.step = position - self.position;
                self.place(frame, edges, position, Some(found))
            }
            _ if change.is_in_place() => {
                self.step = 0;
                self.skipped(frame, StitchStatus::NoMatch)
            }
            // Lost after scrolling too fast; the frame may be back at a known place.
            _ => {
                let found = Lookup::new(self, &edges, change.changed).and_then(|lookup| {
                    let found = lookup.find()?;
                    lookup.is_elsewhere(&found, reference).then_some(found)
                });
                self.relocate(frame, edges, found)
            }
        }
    }

    /// Looks for a separate selection anywhere in the stitched image.
    fn locate(&mut self, frame: &Image, edges: Edges) -> StitchResult {
        let found = Lookup::new(self, &edges, Mask::all(&edges)).and_then(|lookup| lookup.find());
        self.relocate(frame, edges, found)
    }

    fn relocate(&mut self, frame: &Image, edges: Edges, found: Option<Match>) -> StitchResult {
        self.step = 0;
        match found {
            Some(found) => self.place(frame, edges, found.offset, None),
            None => self.skipped(frame, StitchStatus::NoMatch),
        }
    }

    /// Whether a frame at `position` reaches the first or last row of the image.
    fn at_edge(&self, position: i32, height: usize) -> bool {
        position <= 0 || position + height as i32 >= self.height() as i32
    }

    /// Takes over a frame whose position is known; `followed` is how it was
    /// found relative to the reference.
    fn place(
        &mut self,
        frame: &Image,
        edges: Edges,
        position: i32,
        followed: Option<Match>,
    ) -> StitchResult {
        let height = edges.height;
        let above = (-position).max(0) as usize;
        let below = (position + height as i32 - self.height() as i32).max(0) as usize;
        // The leading part of the view is taken again from the newest frame. It
        // replaces rows that had not been painted yet and a sticky bar at that
        // edge. The trailing part is left out: a bar there may cover content.
        let (added, edge) = if above > 0 {
            let trailing = (height / 4).min(height.saturating_sub(above) / 2);
            self.make_room_at_start(above);
            self.write_rows(frame, &edges, 0..height - trailing, 0);
            (above, Some(Edge::Start))
        } else if position + height as i32 >= self.height() as i32 {
            let trailing = (height / 4).min(height.saturating_sub(below) / 2);
            self.write_rows(
                frame,
                &edges,
                trailing..height,
                position as usize + trailing,
            );
            (below, (below > 0).then_some(Edge::End))
        } else {
            (0, None)
        };
        self.position = position.max(0);
        // Keeping the reference for a while stops rounding errors of fractional
        // scrolling from adding up.
        let near = |found: &Match| {
            found.unexplained < 0.25 && (found.offset.unsigned_abs() as usize) < height / 4
        };
        match (&mut self.reference, followed.filter(near)) {
            (Some((_, reference_position)), Some(found)) => {
                *reference_position = self.position - found.offset;
            }
            _ => self.reference = Some((edges, self.position)),
        }
        self.accepted += usize::from(added > 0);
        StitchResult {
            added: added as u32,
            edge,
            ..self.skipped(
                frame,
                if added > 0 {
                    StitchStatus::Appended
                } else {
                    StitchStatus::NoProgress
                },
            )
        }
    }

    /// Copies frame rows over the image from row `at`, extending it as needed.
    fn write_rows(&mut self, frame: &Image, edges: &Edges, rows: Range<usize>, at: usize) {
        overwrite(&mut self.full_cells, at, &edges.cells[rows.clone()]);
        self.edit_pixels(|pixels, row| {
            let source = &frame.as_raw()[rows.start * row..rows.end * row];
            overwrite(pixels, at * row, source);
        });
    }

    fn make_room_at_start(&mut self, rows: usize) {
        self.full_cells
            .splice(0..0, std::iter::repeat_n([0; BLOCK], rows));
        self.edit_pixels(|pixels, row| {
            pixels.splice(0..0, std::iter::repeat_n(0, rows * row));
        });
    }

    /// Lets `edit` change the number of rows; it also gets the bytes per row.
    fn edit_pixels(&mut self, edit: impl FnOnce(&mut Vec<u8>, usize)) {
        if let Some(full) = self.full.take() {
            let width = full.width();
            let row = width as usize * 4;
            let mut pixels = full.into_raw();
            edit(&mut pixels, row);
            self.full = Image::from_raw(width, (pixels.len() / row) as u32, pixels);
        }
    }

    /// Pads the frame or the image so that both have the same width.
    fn fit_width(&mut self, frame: Image) -> (Image, Edges) {
        let frame = match self.full.take() {
            Some(full) if full.width() < frame.width() => {
                let full = pad_width(full, frame.width());
                self.full_cells = Edges::new(&full).cells;
                self.full = Some(full);
                frame
            }
            Some(full) => {
                let frame = pad_width(frame, full.width());
                self.full = Some(full);
                frame
            }
            None => frame,
        };
        let edges = Edges::new(&frame);
        (frame, edges)
    }
}

fn overwrite<T: Copy>(target: &mut Vec<T>, at: usize, source: &[T]) {
    let known = (target.len() - at).min(source.len());
    target[at..at + known].copy_from_slice(&source[..known]);
    target.extend_from_slice(&source[known..]);
}

fn pad_width(image: Image, width: u32) -> Image {
    if image.width() >= width {
        return image;
    }
    let mut padded = Image::new(width, image.height());
    let rows = image.as_raw().chunks_exact(image.width() as usize * 4);
    for (target, source) in padded.chunks_exact_mut(width as usize * 4).zip(rows) {
        target[..source.len()].copy_from_slice(source);
    }
    padded
}

/// Edge map of an image: brightness steps along the diagonal, which react to
/// horizontal and vertical edges but hardly to a blurred background.
#[derive(Debug)]
struct Edges {
    width: usize,
    height: usize,
    /// Blocks per row; the last one is padded.
    blocks: usize,
    /// One byte per pixel, 128 meaning no step.
    steps: Vec<Block>,
    /// One block per row: edge energy of 64 slices of the row.
    cells: Vec<Block>,
}

impl Edges {
    fn new(image: &Image) -> Self {
        Self::of_rows(image, 0..image.height() as usize)
    }

    /// The first row has no row above to compare with and stays empty.
    fn of_rows(image: &Image, rows: Range<usize>) -> Self {
        let width = image.width() as usize;
        let height = rows.len();
        let blocks = width.div_ceil(BLOCK);
        let mut steps = vec![[128; BLOCK]; blocks * height];
        let mut cells = vec![[0; BLOCK]; height];
        let levels = energy_levels();
        let mut above = vec![0u8; width];
        let mut current = vec![0u8; width];
        for (y, source) in rows.enumerate() {
            let source = &image.as_raw()[source * width * 4..(source + 1) * width * 4];
            for (gray, pixel) in current.iter_mut().zip(source.chunks_exact(4)) {
                let [r, g, b] = [pixel[0] as u32, pixel[1] as u32, pixel[2] as u32];
                *gray = ((r * 77 + g * 150 + b * 29) >> 8) as u8;
            }
            if y > 0 {
                let row = steps[y * blocks..(y + 1) * blocks].as_flattened_mut();
                for ((step, here), corner) in row[1..].iter_mut().zip(&current[1..]).zip(&above) {
                    *step = (*here as i16 - *corner as i16 + 128).clamp(1, 255) as u8;
                }
                for (cell, energy) in cells[y].iter_mut().enumerate() {
                    let part = &row[cell * width / BLOCK..(cell + 1) * width / BLOCK];
                    if !part.is_empty() {
                        let sum: u32 = part.iter().map(|step| step.abs_diff(128) as u32).sum();
                        let level = sum as usize * 16 / part.len();
                        *energy = levels[level.min(levels.len() - 1)];
                    }
                }
            }
            std::mem::swap(&mut above, &mut current);
        }
        Self {
            width,
            height,
            blocks,
            steps,
            cells,
        }
    }

    fn row(&self, y: usize) -> &[Block] {
        &self.steps[y * self.blocks..(y + 1) * self.blocks]
    }
}

/// Maps edge energy to a byte by its square root, so faint text still counts.
fn energy_levels() -> &'static [u8; 2048] {
    static LEVELS: std::sync::OnceLock<[u8; 2048]> = std::sync::OnceLock::new();
    LEVELS
        .get_or_init(|| std::array::from_fn(|energy| ((energy as f32).sqrt() * 5.6).round() as u8))
}

/// Difference of two rows of cells where either mask is set.
fn cell_difference(a: &Block, b: &Block, a_mask: &Block, b_mask: &Block) -> u32 {
    sum(&std::array::from_fn(|x| {
        a[x].abs_diff(b[x]) & (a_mask[x] | b_mask[x])
    }))
}

/// Adds up all bytes, eight at a time in four 16-bit lanes. A plain sum is
/// compiled to byte by byte code in some places.
#[inline(always)]
fn sum(block: &Block) -> u32 {
    const EVEN: u64 = 0x00ff_00ff_00ff_00ff;
    let lanes: u64 = block
        .chunks_exact(8)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
        .map(|bytes| (bytes & EVEN) + (bytes >> 8 & EVEN))
        .sum();
    (lanes.wrapping_mul(0x0001_0001_0001_0001) >> 48) as u32
}

/// Difference of two steps, or 0 while they plausibly show the same edge: the
/// brightness behind translucent windows varies, and so do the edges on it.
#[inline(always)]
fn mismatch(a: u8, b: u8) -> u8 {
    let gap = a.abs_diff(b);
    let step = a.abs_diff(128).max(b.abs_diff(128));
    if gap > step / 2 { gap } else { 0 }
}

/// Differences between what is seen and two predictions, and between these,
/// where they are more than `least_gap` apart. Kept out of line, because it is
/// not vectorized when inlined.
#[inline(never)]
fn compare_blocks(seen: &Block, a: &Block, b: &Block, mask: &Block, least_gap: u8) -> [u32; 3] {
    let gap: Block = std::array::from_fn(|x| {
        let gap = mismatch(a[x], b[x]);
        if gap > least_gap { gap & mask[x] } else { 0 }
    });
    let differ: Block = std::array::from_fn(|x| if gap[x] > 0 { 255 } else { 0 });
    [
        sum(&std::array::from_fn(|x| seen[x].abs_diff(a[x]) & differ[x])),
        sum(&std::array::from_fn(|x| seen[x].abs_diff(b[x]) & differ[x])),
        sum(&gap),
    ]
}

/// Marks what to compare.
struct Mask {
    /// 255 for the pixels to compare, in the layout of `Edges::steps`.
    pixels: Vec<Block>,
    /// 255 for the cells that contain such a pixel.
    cells: Vec<Block>,
    /// Steps up to this size are texture of the background, e.g. the noise
    /// that compositors add to blur.
    floor: u8,
}

impl Mask {
    fn all(edges: &Edges) -> Self {
        Self {
            pixels: vec![[255; BLOCK]; edges.steps.len()],
            cells: vec![[255; BLOCK]; edges.height],
            floor: 0,
        }
    }
}

/// The difference between a frame and the reference at the same screen position.
struct Change<'a> {
    frame: &'a Edges,
    reference: &'a Edges,
    changed: Mask,
    /// Edge energy of the changed pixels.
    moved: u64,
}

impl<'a> Change<'a> {
    fn new(frame: &'a Edges, reference: &'a Edges) -> Self {
        let mut pixels = vec![[0; BLOCK]; frame.steps.len()];
        let mut cells = vec![[0; BLOCK]; frame.height];
        let (mut moved, mut unmoved, mut still) = (0u64, 0u64, 0u64);
        for ((mask, a), b) in pixels.iter_mut().zip(&frame.steps).zip(&reference.steps) {
            *mask = std::array::from_fn(|x| if a[x] == b[x] { 0 } else { 255 });
            let block_moved = sum(&std::array::from_fn(|x| a[x].abs_diff(b[x])));
            let block_unmoved = sum(&std::array::from_fn(|x| a[x].abs_diff(128) & !mask[x]));
            let block_still = sum(&std::array::from_fn(|x| !mask[x] & 1));
            moved += block_moved as u64;
            unmoved += block_unmoved as u64;
            still += block_still as u64;
        }
        let width = frame.width;
        for (cells, row) in cells.iter_mut().zip(pixels.chunks_exact(frame.blocks)) {
            let row = row.as_flattened();
            for (cell, any) in cells.iter_mut().enumerate() {
                let part = &row[cell * width / BLOCK..(cell + 1) * width / BLOCK];
                *any = part.iter().fold(0, |any, changed| any | changed);
            }
        }
        Self {
            frame,
            reference,
            changed: Mask {
                pixels,
                cells,
                floor: (2 * unmoved / still.max(1)).min(DISTINCT_STEP as u64) as u8,
            },
            moved,
        }
    }

    /// Whether it is just a detail that changed: scrolling affects nearly all
    /// rows that show anything, even if only a few digits of each differ. The
    /// reference stays valid then.
    fn is_in_place(&self) -> bool {
        let distinct = |step: u8| step.abs_diff(128) > DISTINCT_STEP;
        let (mut rows, mut changed_rows) = (0, 0);
        for y in 0..self.frame.height {
            let frame = self.frame.row(y).as_flattened().iter();
            let reference = self.reference.row(y).as_flattened();
            let (mut any, mut changed) = (false, false);
            for (&a, &b) in frame.zip(reference) {
                let visible = distinct(a) || distinct(b);
                any |= visible;
                changed |= visible && a != b;
            }
            rows += usize::from(any);
            changed_rows += usize::from(changed);
        }
        changed_rows * 3 < rows
    }

    /// Frame rows whose counterpart at `offset` is within the reference.
    fn rows(&self, offset: i32) -> Range<usize> {
        let height = self.frame.height as i32;
        (-offset).max(0) as usize..(height - offset).min(height) as usize
    }

    fn mask(&self, y: usize) -> &[Block] {
        &self.changed.pixels[y * self.frame.blocks..(y + 1) * self.frame.blocks]
    }

    /// The offset that explains the change: row `y` of the frame shows what
    /// row `y + offset` of the reference showed.
    fn find_offset(&self, predicted: i32) -> Option<Match> {
        if self.moved == 0 {
            return None;
        }
        let height = self.frame.height;
        let reach = (height - min_overlap(height)) as i32;
        let step = height.div_ceil(COARSE_ROWS);
        let cells = &self.changed.cells;
        let active: Vec<u32> = cells
            .iter()
            .map(|row| row.iter().map(|cell| (cell & 1) as u32).sum())
            .collect();
        let scores: Vec<f32> = (-reach..=reach)
            .map(|offset| {
                if offset == 0 {
                    return f32::INFINITY;
                }
                let (mut cost, mut count) = (0, 0);
                for y in self.rows(offset).step_by(step) {
                    let other = (y as i32 + offset) as usize;
                    if active[y] + active[other] > 0 {
                        count += active[y] + active[other];
                        cost += cell_difference(
                            &self.frame.cells[y],
                            &self.reference.cells[other],
                            &cells[y],
                            &cells[other],
                        );
                    }
                }
                coarse_score(cost, count)
            })
            .collect();
        let mut offsets = best_offsets(&scores, -reach, CANDIDATES);
        // Among repeating rows the expected offset may not stand out.
        let predicted = predicted.clamp(-reach, reach);
        let first = (predicted - reach / 6).max(-reach);
        let last = (predicted + reach / 6).min(reach);
        let expected = &scores[(first + reach) as usize..=(last + reach) as usize];
        offsets.extend(best_offsets(expected, first, CANDIDATES / 2));
        offsets.sort_unstable();
        offsets.dedup();
        choose(
            offsets,
            Some(predicted),
            |offset| MIN_LEAD + EXTRA_LEAD * offset.abs() as f32 / height as f32,
            |offset| self.verify(offset),
            |a, b| self.preference(a, b),
        )
    }

    /// Measures how well `offset` explains the moved detail. None if there is
    /// too little of it to tell.
    fn verify(&self, offset: i32) -> Option<Match> {
        let height = self.frame.height;
        if offset == 0 || offset.unsigned_abs() as usize > height - min_overlap(height) {
            return None;
        }
        let mut tally = Tally::new(self.frame.blocks, self.changed.floor);
        for (index, y) in self.rows(offset).enumerate() {
            let other = (y as i32 + offset) as usize;
            tally.add_row(
                index,
                self.frame.row(y),
                self.reference.row(other),
                self.mask(y),
                self.mask(other),
            );
        }
        tally.result(offset)
    }

    /// How clearly the changed pixels support offset `a` over `b`, from -1 to
    /// 1. None if the two hardly predict anything different.
    fn preference(&self, a: i32, b: i32) -> Option<f32> {
        support(
            self.rows(a.min(b)).start..self.rows(a.max(b)).end,
            |y| self.frame.row(y),
            |y| self.reference.row((y as i32 + a) as usize),
            |y| self.reference.row((y as i32 + b) as usize),
            |y| self.mask(y),
        )
    }

    /// Tells scrolled content from a caret or a hover highlight that moved to
    /// another row while everything else stayed.
    fn is_scrolled(&self, found: &Match) -> bool {
        let all = vec![[255; BLOCK]; self.frame.blocks];
        support(
            self.rows(found.offset),
            |y| self.frame.row(y),
            |y| self.reference.row((y as i32 + found.offset) as usize),
            |y| self.reference.row(y),
            |_| &all,
        )
        .is_none_or(|support| {
            // A small overlap may consist of little more than the highlight.
            let small = found.offset.unsigned_abs() as usize > self.frame.height / 3;
            let sure = support > CLEAR_SUPPORT || !small || !self.is_in_place();
            support > MIN_SUPPORT && sure
        })
    }
}

/// How clearly the rows seen support prediction `a` over `b`, from -1 to 1.
/// None if the two are hardly different.
fn support<'a>(
    rows: Range<usize>,
    seen: impl Fn(usize) -> &'a [Block],
    a: impl Fn(usize) -> &'a [Block],
    b: impl Fn(usize) -> &'a [Block],
    mask: impl Fn(usize) -> &'a [Block],
) -> Option<f32> {
    // Texture of the background says nothing, unless there is nothing else.
    [DISTINCT_STEP, 0].into_iter().find_map(|least_gap| {
        let (mut against_a, mut against_b, mut apart) = (0u64, 0u64, 0u64);
        for y in rows.clone() {
            let blocks = seen(y).iter().zip(a(y)).zip(b(y)).zip(mask(y));
            for (((seen, a), b), mask) in blocks {
                let [block_a, block_b, block_apart] = compare_blocks(seen, a, b, mask, least_gap);
                against_a += block_a as u64;
                against_b += block_b as u64;
                apart += block_apart as u64;
            }
        }
        (apart >= MIN_EVIDENCE as u64 / 10)
            .then(|| (against_b as f32 - against_a as f32) / apart as f32)
    })
}

/// A search for a frame in the stitched image; offsets are its first row there.
struct Lookup<'a> {
    canvas: &'a Image,
    canvas_cells: &'a [Block],
    frame: &'a Edges,
    mask: Mask,
}

impl<'a> Lookup<'a> {
    fn new(stitcher: &'a Stitcher, frame: &'a Edges, mask: Mask) -> Option<Self> {
        Some(Self {
            canvas: stitcher.full.as_ref()?,
            canvas_cells: &stitcher.full_cells,
            frame,
            mask,
        })
    }

    fn offsets(&self) -> RangeInclusive<i32> {
        let height = self.canvas_cells.len();
        let overlap = min_overlap(self.frame.height).min(height) as i32;
        overlap - self.frame.height as i32..=height as i32 - overlap
    }

    /// Frame rows that lie within the canvas at `offset`.
    fn rows(&self, offset: i32) -> Range<usize> {
        let end = (self.canvas_cells.len() as i32 - offset).min(self.frame.height as i32);
        (-offset).max(0) as usize..end as usize
    }

    fn find(&self) -> Option<Match> {
        let step = self.frame.height.div_ceil(LOOKUP_ROWS);
        let scores: Vec<f32> = self
            .offsets()
            .map(|offset| {
                let (mut cost, mut count) = (0, 0);
                for y in self.rows(offset).step_by(step) {
                    let a = &self.frame.cells[y];
                    let b = &self.canvas_cells[(y as i32 + offset) as usize];
                    let mask = &self.mask.cells[y];
                    cost += cell_difference(a, b, mask, mask);
                    for x in 0..BLOCK {
                        count += u32::from(a[x] | b[x] != 0) & mask[x] as u32;
                    }
                }
                coarse_score(cost, count)
            })
            .collect();
        choose(
            best_offsets(&scores, *self.offsets().start(), CANDIDATES),
            None,
            |_| MIN_LEAD + EXTRA_LEAD,
            |offset| self.verify(offset),
            |_, _| None,
        )
    }

    /// Corrects a position that is known up to a few rows.
    fn align(&self, position: i32) -> Option<i32> {
        (position - 6..=position + 6)
            .filter_map(|offset| self.verify(offset))
            .min_by(|a, b| a.unexplained.total_cmp(&b.unexplained))
            .map(|found| found.offset)
    }

    /// Whether the whole frame rather shows what is found there than what the
    /// reference showed at the same screen position.
    fn is_elsewhere(&self, found: &Match, reference: &Edges) -> bool {
        let rows = self.rows(found.offset);
        let canvas = self.canvas_edges(found.offset);
        let all = vec![[255; BLOCK]; self.frame.blocks];
        support(
            rows.start + 1..rows.end,
            |y| self.frame.row(y),
            |y| canvas.row(y - rows.start),
            |y| reference.row(y),
            |_| &all,
        )
        .is_none_or(|support| support > MIN_SUPPORT)
    }

    /// Edge map of the rows that the frame covers at `offset`.
    fn canvas_edges(&self, offset: i32) -> Edges {
        let rows = self.rows(offset);
        let start = (rows.start as i32 + offset) as usize;
        Edges::of_rows(self.canvas, start..start + rows.len())
    }

    fn verify(&self, offset: i32) -> Option<Match> {
        if !self.offsets().contains(&offset) {
            return None;
        }
        let rows = self.rows(offset);
        let canvas = self.canvas_edges(offset);
        let blocks = self.frame.blocks;
        let mut tally = Tally::new(blocks, self.mask.floor);
        // The first row of an edge map is empty, so skip it.
        for (index, y) in rows.enumerate().skip(1) {
            let mask = &self.mask.pixels[y * blocks..(y + 1) * blocks];
            tally.add_row(index, self.frame.row(y), canvas.row(index), mask, mask);
        }
        tally.result(offset)
    }
}

#[derive(Clone, Copy, Debug)]
struct Match {
    offset: i32,
    /// Share of the compared detail that differs, from 0 to 1.
    unexplained: f32,
    /// Detail that was compared.
    evidence: u32,
}

/// Compares edge maps tile by tile. Each tile counts by the detail in it up to
/// a cap; blank areas say nothing, whichever way they are aligned.
struct Tally {
    floor: u8,
    /// Mismatch and detail of the current row of tiles.
    tiles: Vec<(u32, u32)>,
    cost: f32,
    evidence: u32,
}

impl Tally {
    fn new(blocks: usize, floor: u8) -> Self {
        Self {
            floor,
            tiles: vec![(0, 0); blocks],
            cost: 0.0,
            evidence: 0,
        }
    }

    /// Adds row number `index`, compared where either mask is set.
    fn add_row(
        &mut self,
        index: usize,
        a: &[Block],
        b: &[Block],
        a_mask: &[Block],
        b_mask: &[Block],
    ) {
        if index % TILE_ROWS == 0 {
            self.finish_tiles();
        }
        let floor = self.floor;
        let masks = a_mask.iter().zip(b_mask);
        for ((tile, (a, b)), (a_mask, b_mask)) in
            self.tiles.iter_mut().zip(a.iter().zip(b)).zip(masks)
        {
            let detail: Block = std::array::from_fn(|x| {
                let step = a[x].abs_diff(128).max(b[x].abs_diff(128));
                let visible = if step > floor { 255 } else { 0 };
                step & visible & (a_mask[x] | b_mask[x])
            });
            let cost = sum(&std::array::from_fn(|x| {
                let gap = a[x].abs_diff(b[x]);
                if gap > detail[x] / 2 && detail[x] > 0 {
                    gap
                } else {
                    0
                }
            }));
            let detail = sum(&detail);
            tile.0 += cost;
            tile.1 += detail;
        }
    }

    fn finish_tiles(&mut self) {
        for (cost, detail) in &mut self.tiles {
            if *detail > 0 {
                let weight = (*detail).min(TILE_CAP);
                self.cost += weight as f32 * (*cost as f32 / *detail as f32).min(1.0);
                self.evidence += weight;
            }
            (*cost, *detail) = (0, 0);
        }
    }

    fn result(mut self, offset: i32) -> Option<Match> {
        self.finish_tiles();
        (self.evidence >= MIN_EVIDENCE).then(|| Match {
            offset,
            unexplained: self.cost / self.evidence as f32,
            evidence: self.evidence,
        })
    }
}

fn min_overlap(height: usize) -> usize {
    (height / 12).max(12).min(height)
}

fn coarse_score(cost: u32, count: u32) -> f32 {
    if count < 24 {
        return f32::INFINITY;
    }
    // Few cells agree by accident more easily than many.
    cost as f32 / count as f32 + 60.0 / (count as f32).sqrt()
}

/// Picks up to `count` of the best local minima; `first` is the offset of `scores[0]`.
fn best_offsets(scores: &[f32], first: i32, count: usize) -> Vec<i32> {
    let mut minima: Vec<usize> = (0..scores.len())
        .filter(|&index| {
            scores[index].is_finite()
                && (index == 0 || scores[index] <= scores[index - 1])
                && (index + 1 == scores.len() || scores[index] <= scores[index + 1])
        })
        .collect();
    minima.sort_by(|&a, &b| scores[a].total_cmp(&scores[b]));
    minima.truncate(count);
    minima.iter().map(|&index| first + index as i32).collect()
}

/// Verifies candidate offsets and returns the winner if it is a clear one.
/// `lead` is how far others have to stay behind, `preference` tells from -1 to
/// 1 whether the first of two offsets fits better than the second.
fn choose(
    offsets: Vec<i32>,
    predicted: Option<i32>,
    lead: impl Fn(i32) -> f32,
    verify: impl Fn(i32) -> Option<Match>,
    preference: impl Fn(i32, i32) -> Option<f32>,
) -> Option<Match> {
    let mut matches: Vec<Match> = offsets.into_iter().filter_map(&verify).collect();
    matches.sort_by(|a, b| a.unexplained.total_cmp(&b.unexplained));
    let mut best = *matches.first()?;
    // Offsets a few rows away fit partly, as strokes still overlap. Offsets
    // that compare next to nothing do not count.
    let lead = lead(best.offset);
    let is_rival = |rival: &Match| {
        let distance = (rival.offset - best.offset).abs();
        let lead = if distance > 8 { lead } else { lead / 3.0 };
        distance > 2
            && rival.unexplained < best.unexplained + lead
            && rival.evidence > best.evidence / 4
    };
    let rivals: Vec<Match> = matches.into_iter().filter(is_rival).collect();
    if best.unexplained > MAX_UNEXPLAINED || (best.unexplained > EXACT && !rivals.is_empty()) {
        return None;
    }
    // Repeating rows fit several offsets. Where these disagree decides.
    let surprise = |found: &Match| predicted.map_or(0, |offset| (found.offset - offset).abs());
    for rival in rivals {
        let preference = preference(best.offset, rival.offset).unwrap_or_else(|| {
            let margin = rival.unexplained - best.unexplained;
            if margin.abs() > best.unexplained * 0.2 + 0.004 {
                margin.signum()
            } else {
                0.0
            }
        });
        if predicted.is_none() && preference.abs() < 0.08 {
            return None;
        }
        // Scrolling goes on rather than jumping to and fro: the farther from
        // where the content is expected, the clearer the evidence has to be.
        let detour = (surprise(&best) - surprise(&rival)) as f32;
        let needed = (detour / 200.0).clamp(-0.5, 0.5);
        if preference < needed {
            best = rival;
        }
    }
    if best.unexplained > 0.02 {
        // Fractional scrolling fits two neighbouring offsets about equally.
        for offset in [best.offset - 1, best.offset + 1] {
            if let Some(near) = verify(offset)
                && near.unexplained < best.unexplained
            {
                best = near;
            }
        }
    }
    Some(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 320;
    const VIEW: u32 = 240;

    fn noise(x: i32, y: i32) -> u32 {
        let mut hash = (x as u32).wrapping_mul(0x9e37_79b1) ^ (y as u32).wrapping_mul(0x85eb_ca77);
        hash = (hash ^ hash >> 15).wrapping_mul(0x2c1b_3c6d);
        hash ^ hash >> 13
    }

    /// Ink of a page of text: lines of 20 rows, letters of 6 columns.
    fn text(x: i32, y: i32) -> bool {
        let (line, row) = (y.div_euclid(20), y.rem_euclid(20));
        let (letter, column) = (x / 6, x % 6);
        let length = 20 + (noise(line, 1) % 30) as i32;
        let space = noise(letter, line) % 6 == 0;
        let inside = (4..14).contains(&row) && column < 5 && letter < length && !space;
        inside && noise(letter * 8 + column, line * 32 + row / 2) % 2 == 0
    }

    /// Like `text`, but every line is the same except for a counter.
    fn log(x: i32, y: i32) -> bool {
        let line = y.div_euclid(20);
        let counter = (60..84).contains(&x);
        text(x, y - 20 * if counter { 0 } else { line })
    }

    /// A smooth picture that stays on the screen.
    fn wallpaper(x: u32, y: u32) -> f32 {
        (x as f32 / 23.0).sin() * 60.0 + (y as f32 / 17.0).cos() * 50.0 + 120.0
    }

    /// The view of a page that starts at row `top`, drawn by `pixel` from the
    /// column, the row on the screen and the row on the page.
    fn view(top: i32, pixel: impl Fn(u32, u32, i32) -> u8) -> Image {
        Image::from_fn(WIDTH, VIEW, |x, y| {
            let value = pixel(x, y, top + y as i32);
            Rgba([value, value, value, 255])
        })
    }

    fn page(top: i32) -> Image {
        view(top, |x, _, y| if text(x as i32, y) { 30 } else { 240 })
    }

    /// Records views at the given rows and expects a seamless image of `page`.
    fn expect_page(tops: &[i32], page: impl Fn(i32) -> Image) {
        let mut stitcher = Stitcher::new();
        for &top in tops {
            stitcher.push_frame(page(top));
        }
        let first = *tops.iter().min().expect("views");
        let last = *tops.iter().max().expect("views");
        let full = stitcher.image().expect("stitched image");
        assert_eq!(full.height() as i32, last - first + VIEW as i32);
        for top in (first..=last).step_by(40) {
            let expected = page(top);
            for y in 0..VIEW {
                for x in 0..WIDTH {
                    assert_eq!(
                        full.get_pixel(x, (top - first) as u32 + y),
                        expected.get_pixel(x, y),
                        "column {x}, row {}",
                        top - first + y as i32
                    );
                }
            }
        }
    }

    /// Records views and expects each one at its place in the image.
    fn expect_positions(tops: &[i32], page: impl Fn(i32) -> Image) {
        let mut stitcher = Stitcher::new();
        for &top in tops {
            let result = stitcher.push_frame(page(top));
            assert_eq!(result.position, top - tops[0], "view at row {top}");
        }
        let last = tops.iter().max().expect("views");
        let height = stitcher.image().expect("stitched image").height();
        assert_eq!(height as i32, last - tops[0] + VIEW as i32);
    }

    #[test]
    fn stitches_in_both_directions() {
        expect_page(&[0, 60, 150], page);
        expect_page(&[300, 240, 90], page);
        expect_page(&[100, 160, 80, 20, 200, 340], page);
    }

    #[test]
    fn reports_what_was_added() {
        let mut stitcher = Stitcher::new();
        let summary = |result: StitchResult| (result.status, result.edge, result.added);
        let first = stitcher.push_frame(page(100));
        assert_eq!(summary(first), (StitchStatus::FirstFrame, None, VIEW));
        let same = stitcher.push_frame(page(100));
        assert_eq!(summary(same), (StitchStatus::Unchanged, None, 0));
        let down = stitcher.push_frame(page(160));
        assert_eq!(summary(down), (StitchStatus::Appended, Some(Edge::End), 60));
        let back = stitcher.push_frame(page(130));
        assert_eq!(summary(back), (StitchStatus::NoProgress, None, 0));
        assert_eq!(back.position, 30);
        let up = stitcher.push_frame(page(80));
        assert_eq!(summary(up), (StitchStatus::Appended, Some(Edge::Start), 20));
        assert_eq!((stitcher.frames(), stitcher.accepted()), (5, 3));
    }

    #[test]
    fn keeps_the_last_rows_of_a_page() {
        expect_page(&[0, 80, 160, 163, 164], page);
    }

    #[test]
    fn survives_a_jump_and_continues_after_coming_back() {
        let mut stitcher = Stitcher::new();
        for top in [0, 100] {
            stitcher.push_frame(page(top));
        }
        let lost = stitcher.push_frame(page(2000));
        assert_eq!(lost.status, StitchStatus::NoMatch);
        let found = stitcher.push_frame(page(180));
        assert_eq!((found.status, found.added), (StitchStatus::Appended, 80));
        assert_eq!(stitcher.image().expect("image").height(), 180 + VIEW);
    }

    #[test]
    fn follows_faint_text() {
        expect_page(&[0, 30, 90, 170, 260], |top| {
            view(top, |x, _, y| if text(x as i32, y) { 232 } else { 240 })
        });
    }

    #[test]
    fn follows_text_over_a_still_wallpaper() {
        for opacity in [0.8, 0.5] {
            expect_positions(&[0, 7, 30, 90, 170, 260, 330], |top| {
                view(top, |x, y, row| {
                    let ink = if text(x as i32, row) { 230.0 } else { 20.0 };
                    (ink * opacity + wallpaper(x, y) * (1.0 - opacity)) as u8
                })
            });
        }
    }

    #[test]
    fn follows_repeating_lines() {
        let tops: Vec<i32> = (0..20).map(|step| step * 13).collect();
        expect_page(&tops, |top| {
            view(top, |x, _, y| if log(x as i32, y) { 30 } else { 240 })
        });
    }

    #[test]
    fn follows_jumps_by_many_repeating_lines() {
        expect_page(&[400, 300, 180, 40, 0, 140], |top| {
            view(top, |x, _, y| if log(x as i32, y) { 30 } else { 240 })
        });
    }

    #[test]
    fn a_moving_highlight_is_not_scrolling() {
        let mut stitcher = Stitcher::new();
        for selected in [2, 3, 4, 7, 1, 2, 11, 0, 9] {
            stitcher.push_frame(view(0, |x, _, y| {
                let ink = text(x as i32, y);
                match (y / 20 == selected, ink) {
                    (true, true) => 250,
                    (true, false) => 90,
                    (false, true) => 30,
                    (false, false) => 240,
                }
            }));
        }
        assert_eq!(stitcher.image().expect("image").height(), VIEW);
    }

    #[test]
    fn a_sticky_header_appears_once() {
        let mut stitcher = Stitcher::new();
        for top in [0, 50, 120, 190, 280] {
            stitcher.push_frame(view(top, |x, y, row| {
                let row = if y < 30 { 5000 + y as i32 } else { row };
                if text(x as i32, row) { 30 } else { 240 }
            }));
        }
        let full = stitcher.image().expect("image");
        assert_eq!(full.height(), 280 + VIEW);
        for y in 30..full.height() {
            for x in 0..WIDTH {
                let expected = if text(x as i32, y as i32) { 30 } else { 240 };
                assert_eq!(full.get_pixel(x, y)[0], expected, "column {x}, row {y}");
            }
        }
    }

    #[test]
    fn selections_may_differ_in_size() {
        let mut stitcher = Stitcher::new();
        stitcher.push_selection(page(0));
        let narrow = image::imageops::crop_imm(&page(150), 0, 0, 260, 200).to_image();
        let result = stitcher.push_selection(narrow);
        assert_eq!((result.position, result.added), (150, 110));
        let result = stitcher.append_whole(page(900));
        assert_eq!((result.position, result.added), (350, VIEW));
        let full = stitcher.image().expect("image");
        assert_eq!(full.dimensions(), (WIDTH, 350 + VIEW));
    }
}
