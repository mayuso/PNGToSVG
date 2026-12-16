use image::{ImageDecoder, ImageError, ImageReader, Limits, RgbaImage};
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, BufRead, Cursor, Seek};

/// The most memory, in bytes, that decoding a PNG may use: 512 MiB, which is
/// roughly 134 million pixels for an 8-bit RGBA image (about 11,585 × 11,585).
/// Larger images are rejected with [`ImageTooLargeError`].
pub const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;

/// Returned (boxed) by [`convert_file_to_svg`] and [`convert_png_bytes_to_svg`]
/// when decoding the image would need more than [`MAX_DECODE_BYTES`].
/// Use `downcast_ref::<ImageTooLargeError>()` on the error to detect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTooLargeError {
    pub width: u32,
    pub height: u32,
    /// Bytes needed to hold the decoded pixels.
    pub required_bytes: u64,
    /// The limit that was exceeded.
    pub limit_bytes: u64,
}

impl fmt::Display for ImageTooLargeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MIB: u64 = 1024 * 1024;
        write!(
            f,
            "image is too large to convert: {}x{} pixels needs {} MiB to decode, over the {} MiB limit",
            self.width,
            self.height,
            self.required_bytes.div_ceil(MIB),
            self.limit_bytes / MIB
        )
    }
}

impl Error for ImageTooLargeError {}

/// Reads the image at `path` and converts it to an SVG string using
/// [`rgba_image_to_svg_contiguous`].
///
/// # Errors
///
/// Returns an error if the file cannot be opened or decoded as an image, or an
/// [`ImageTooLargeError`] if decoding it would exceed [`MAX_DECODE_BYTES`].
pub fn convert_file_to_svg(path: &std::path::Path) -> Result<String, Box<dyn Error>> {
    let img = decode_rgba(|| ImageReader::open(path))?;
    let (width, height) = img.dimensions();
    let paths = collect_paths(&img);
    drop(img);
    Ok(paths_to_string(width, height, paths))
}

/// Decodes PNG bytes and converts the image to an SVG string using
/// [`rgba_image_to_svg_contiguous`].
///
/// # Errors
///
/// Returns an error if the bytes cannot be decoded as a PNG image, or an
/// [`ImageTooLargeError`] if decoding them would exceed [`MAX_DECODE_BYTES`].
pub fn convert_png_bytes_to_svg(data: &[u8]) -> Result<String, Box<dyn Error>> {
    let img = decode_rgba(|| ImageReader::new(Cursor::new(data)).with_guessed_format())?;
    let (width, height) = img.dimensions();
    let paths = collect_paths(&img);
    drop(img);
    Ok(paths_to_string(width, height, paths))
}

/// Reads the image at `path` and writes its SVG to `out`, like
/// [`convert_file_to_svg`] but without building the whole document as a
/// `String`. Nothing is written to `out` unless the image decodes.
///
/// `out` receives many small writes, so pass a buffered writer such as
/// [`std::io::BufWriter`]. It is flushed before this returns.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or decoded as an image, an
/// [`ImageTooLargeError`] if decoding it would exceed [`MAX_DECODE_BYTES`], or
/// the [`io::Error`] from a failed write.
pub fn write_file_svg<W: io::Write>(path: &std::path::Path, out: W) -> Result<(), Box<dyn Error>> {
    let img = decode_rgba(|| ImageReader::open(path))?;
    let (width, height) = img.dimensions();
    let paths = collect_paths(&img);
    drop(img);
    Ok(emit_svg(width, height, paths, out)?)
}

/// Decodes PNG bytes and writes the image's SVG to `out`, like
/// [`convert_png_bytes_to_svg`] but without building the whole document as a
/// `String`. Nothing is written to `out` unless the image decodes.
///
/// `out` receives many small writes, so pass a buffered writer such as
/// [`std::io::BufWriter`]. It is flushed before this returns.
///
/// # Errors
///
/// Returns an error if the bytes cannot be decoded as a PNG image, an
/// [`ImageTooLargeError`] if decoding them would exceed [`MAX_DECODE_BYTES`],
/// or the [`io::Error`] from a failed write.
pub fn write_png_bytes_svg<W: io::Write>(data: &[u8], out: W) -> Result<(), Box<dyn Error>> {
    let img = decode_rgba(|| ImageReader::new(Cursor::new(data)).with_guessed_format())?;
    let (width, height) = img.dimensions();
    let paths = collect_paths(&img);
    drop(img);
    Ok(emit_svg(width, height, paths, out)?)
}

/// Decodes the image from a reader that `open` creates, under
/// [`MAX_DECODE_BYTES`].
///
/// 8-bit RGB, gray and gray+alpha images are decoded straight into the RGBA
/// buffer and widened in place, so their decoded pixels and the RGBA copy are
/// never in memory at the same time. Other formats go through
/// [`image::DynamicImage::into_rgba8`].
fn decode_rgba<R: BufRead + Seek>(
    open: impl FnOnce() -> io::Result<ImageReader<R>>,
) -> Result<RgbaImage, Box<dyn Error>> {
    let mut reader = open()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder()?;

    let (width, height) = decoder.dimensions();
    let total_bytes = decoder.total_bytes();
    let too_large = || ImageTooLargeError {
        width,
        height,
        required_bytes: total_bytes,
        limit_bytes: MAX_DECODE_BYTES,
    };
    // The same check `ImageReader::decode` makes before allocating.
    if total_bytes > MAX_DECODE_BYTES {
        return Err(Box::new(too_large()));
    }
    let limit_error = |e: ImageError| -> Box<dyn Error> {
        match e {
            ImageError::Limits(_) => Box::new(too_large()),
            e => Box::new(e),
        }
    };

    let channels = match decoder.color_type() {
        image::ColorType::L8 => 1,
        image::ColorType::La8 => 2,
        image::ColorType::Rgb8 => 3,
        image::ColorType::Rgba8 => 4,
        _ => {
            let img = image::DynamicImage::from_decoder(decoder).map_err(limit_error)?;
            return Ok(img.into_rgba8());
        }
    };

    let pixel_count = width as usize * height as usize;
    let mut buf = vec![0u8; pixel_count * 4];
    decoder
        .read_image(&mut buf[..total_bytes as usize])
        .map_err(limit_error)?;

    // Widen from the last pixel back: pixel `i` moves from `channels * i` to
    // `4 * i`, never before its source, so no unread pixel is overwritten.
    match channels {
        1 => {
            for i in (0..pixel_count).rev() {
                let l = buf[i];
                buf[4 * i..4 * i + 4].copy_from_slice(&[l, l, l, 255]);
            }
        }
        2 => {
            for i in (0..pixel_count).rev() {
                let (l, a) = (buf[2 * i], buf[2 * i + 1]);
                buf[4 * i..4 * i + 4].copy_from_slice(&[l, l, l, a]);
            }
        }
        3 => {
            for i in (0..pixel_count).rev() {
                let (r, g, b) = (buf[3 * i], buf[3 * i + 1], buf[3 * i + 2]);
                buf[4 * i..4 * i + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        _ => {}
    }

    Ok(RgbaImage::from_raw(width, height, buf).expect("buffer holds width * height RGBA pixels"))
}

/// Converts an [`RgbaImage`] to an SVG string by finding contiguous regions
/// of identical RGBA color and emitting one compact SVG path per color.
/// Translucent paths are grouped by alpha value under `<g fill-opacity>`
/// elements so the opacity is written once per alpha instead of once per path.
pub fn rgba_image_to_svg_contiguous(img: &RgbaImage) -> String {
    paths_to_string(img.width(), img.height(), collect_paths(img))
}

/// Writes the SVG for an [`RgbaImage`] to `out`. The output is byte-for-byte
/// what [`rgba_image_to_svg_contiguous`] returns, without holding the whole
/// document in memory.
///
/// `out` receives many small writes, so pass a buffered writer such as
/// [`std::io::BufWriter`]. It is flushed before this returns.
///
/// # Errors
///
/// Returns the [`io::Error`] from a failed write or flush.
pub fn write_rgba_image_svg<W: io::Write>(img: &RgbaImage, out: W) -> io::Result<()> {
    emit_svg(img.width(), img.height(), collect_paths(img), out)
}

/// Path data per unique RGBA color, with the start point of the last subpath
/// written to it (so later subpaths can use a shorter relative moveto),
/// sorted by color so the output is deterministic.
type PathsByColor = Vec<([u8; 4], (String, (i32, i32)))>;

/// A cheap hasher for 4-byte colors: the default SipHash is far slower and
/// gains nothing here.
#[derive(Default)]
struct ColorHasher(u64);

impl Hasher for ColorHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }

    fn write_usize(&mut self, _: usize) {}

    fn finish(&self) -> u64 {
        let h = (self.0 | 1 << 40).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^ (h >> 32)
    }
}

/// Emits the SVG into memory, reserving roughly its final size up front.
fn paths_to_string(width: u32, height: u32, paths: PathsByColor) -> String {
    // Path data plus `<path fill="#rrggbb" d="..."/>` per color, the header,
    // and slack for the `<g fill-opacity>` groups.
    let estimate = paths.iter().map(|(_, (d, _))| d.len() + 25).sum::<usize>() + 256;
    let mut out = Vec::with_capacity(estimate);
    emit_svg(width, height, paths, &mut out).expect("writing to a Vec<u8> cannot fail");
    String::from_utf8(out).expect("SVG output is ASCII")
}

/// One bit per pixel: an eighth of the memory of a `Vec<bool>`.
struct BitSet(Vec<u64>);

impl BitSet {
    fn new(len: usize) -> Self {
        BitSet(vec![0; len.div_ceil(64)])
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        (self.0[i / 64] >> (i % 64)) & 1 != 0
    }

    #[inline]
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
}

// A boundary edge is a unit step between two pixel corners ("vertices"),
// packed into a `u64` as `vertex << 2 | direction`, where vertex `(x, y)` is
// `x * (height + 1) + y`. The direction codes follow the order of the end
// point for a fixed start, so sorting the packed edges gives the same order as
// sorting `((start_x, start_y), (end_x, end_y))` tuples. That order decides
// where each subpath starts, so it must not change.
const LEFT: u64 = 0;
const UP: u64 = 1;
const DOWN: u64 = 2;
const RIGHT: u64 = 3;

/// `(dx, dy)` of each direction code.
const STEP: [(i32, i32); 4] = [(-1, 0), (0, -1), (0, 1), (1, 0)];

/// The order in which a contour tries to continue from a vertex.
const TRACE_ORDER: [u64; 4] = [DOWN, RIGHT, UP, LEFT];

/// Flood-fills each contiguous region of identical color and traces its
/// boundary into compact path data, accumulated per color.
fn collect_paths(img: &RgbaImage) -> PathsByColor {
    let width = img.width() as usize;
    let height = img.height() as usize;
    let pixels = &img.as_raw().as_chunks::<4>().0[..width * height];

    // Vertex index of `(x, y)` is `x * stride + y`.
    let stride = height as u64 + 1;
    let edge = |x: usize, y: usize, dir: u64| ((x as u64 * stride + y as u64) << 2) | dir;
    // How the vertex index changes for each direction code.
    let vertex_step = [stride.wrapping_neg(), u64::MAX, 1, stride];

    let mut visited = BitSet::new(width * height);

    use std::fmt::Write;

    let mut seeds: Vec<(u32, u32)> = Vec::new();
    let mut edges: Vec<u64> = Vec::new();
    let mut used = Vec::new();
    let mut piece: Vec<(i32, i32)> = Vec::new();
    let mut paths_by_color = PathsByColor::new();
    // Index into `paths_by_color` for each color: small entries, so lookups
    // are cheap and the table adds little memory.
    let mut index_of: HashMap<[u8; 4], u32, BuildHasherDefault<ColorHasher>> = HashMap::default();

    for y in 0..height {
        for x in 0..width {
            let idx = y * width + x;
            if visited.get(idx) {
                continue;
            }

            let color = pixels[idx];
            if color[3] == 0 {
                continue;
            }

            // Scanline flood fill: each seed grows into its whole horizontal
            // run of `color`. Runs are maximal, so a run is either entirely
            // visited or not at all.
            edges.clear();
            seeds.clear();
            seeds.push((x as u32, y as u32));

            while let Some((sx, sy)) = seeds.pop() {
                let (sx, sy) = (sx as usize, sy as usize);
                let row = sy * width;
                if visited.get(row + sx) {
                    continue;
                }

                let mut x0 = sx;
                while x0 > 0 && pixels[row + x0 - 1] == color {
                    x0 -= 1;
                }
                let mut x1 = sx;
                while x1 + 1 < width && pixels[row + x1 + 1] == color {
                    x1 += 1;
                }
                for i in row + x0..=row + x1 {
                    visited.set(i);
                }

                // The run's left and right sides are always boundaries.
                edges.push(edge(x0, sy, DOWN));
                edges.push(edge(x1 + 1, sy + 1, UP));

                // Above: a boundary on top of each pixel unless the pixel
                // above matches; matching stretches not yet visited are seeds.
                let above = sy.checked_sub(1).map(|ny| ny * width);
                let mut prev_same = false;
                for px in x0..=x1 {
                    match above {
                        Some(nrow) if pixels[nrow + px] == color => {
                            if !prev_same && !visited.get(nrow + px) {
                                seeds.push((px as u32, sy as u32 - 1));
                            }
                            prev_same = true;
                        }
                        _ => {
                            edges.push(edge(px + 1, sy, LEFT));
                            prev_same = false;
                        }
                    }
                }

                // Below, likewise.
                let below = (sy + 1 < height).then(|| (sy + 1) * width);
                let mut prev_same = false;
                for px in x0..=x1 {
                    match below {
                        Some(nrow) if pixels[nrow + px] == color => {
                            if !prev_same && !visited.get(nrow + px) {
                                seeds.push((px as u32, sy as u32 + 1));
                            }
                            prev_same = true;
                        }
                        _ => {
                            edges.push(edge(px, sy + 1, RIGHT));
                            prev_same = false;
                        }
                    }
                }
            }

            edges.sort_unstable();

            used.clear();
            used.resize(edges.len(), false);

            let slot = *index_of.entry(color).or_insert_with(|| {
                paths_by_color.push((color, Default::default()));
                (paths_by_color.len() - 1) as u32
            });
            let (buf, last_start) = &mut paths_by_color[slot as usize].1;

            for i in 0..edges.len() {
                if used[i] {
                    continue;
                }
                used[i] = true;
                let first_edge = edges[i];

                let first_vertex = first_edge >> 2;
                let start = (
                    (first_vertex / stride) as i32,
                    (first_vertex % stride) as i32,
                );
                let (dx, dy) = STEP[(first_edge & 3) as usize];
                let mut vertex = first_vertex.wrapping_add(vertex_step[(first_edge & 3) as usize]);

                piece.clear();
                piece.push(start);
                piece.push((start.0 + dx, start.1 + dy));
                let mut last_dir = first_edge & 3;

                loop {
                    // Edges leaving `vertex` are adjacent in the sorted list,
                    // at most one per direction.
                    let base = vertex << 2;
                    let block_start = edges.partition_point(|&e| e < base);
                    let block = &edges[block_start..(block_start + 4).min(edges.len())];

                    let mut found = false;
                    for dir in TRACE_ORDER {
                        let Some(j) = block.iter().position(|&e| e == base | dir) else {
                            continue;
                        };
                        let j = block_start + j;
                        if used[j] {
                            continue;
                        }
                        used[j] = true;

                        let step = STEP[dir as usize];
                        let last_point = *piece.last().unwrap();
                        let next_point = (last_point.0 + step.0, last_point.1 + step.1);
                        // A step in the same direction extends the last
                        // segment, so each straight side is one `h` or `v`.
                        if dir == last_dir {
                            piece.pop();
                        }
                        piece.push(next_point);
                        last_dir = dir;
                        vertex = vertex.wrapping_add(vertex_step[dir as usize]);
                        found = true;
                        break;
                    }

                    if !found || piece.first() == piece.last() {
                        break;
                    }
                }

                if piece.first() == piece.last() {
                    piece.pop();
                }

                if piece.is_empty() {
                    continue;
                }

                let (sx, sy) = piece[0];
                if buf.is_empty() {
                    let _ = write!(buf, "M{},{}", sx, sy);
                } else {
                    // After `Z` the current point is the previous subpath's
                    // start, so later subpaths can use a shorter relative
                    // moveto. The comma is optional before a negative y.
                    let dx = sx - last_start.0;
                    let dy = sy - last_start.1;
                    if dy < 0 {
                        let _ = write!(buf, "m{}{}", dx, dy);
                    } else {
                        let _ = write!(buf, "m{},{}", dx, dy);
                    }
                }
                *last_start = (sx, sy);
                let mut prev = piece[0];
                for &p in &piece[1..] {
                    let dx = p.0 - prev.0;
                    let dy = p.1 - prev.1;
                    if dy == 0 {
                        let _ = write!(buf, "h{}", dx);
                    } else {
                        let _ = write!(buf, "v{}", dy);
                    }
                    prev = p;
                }
                buf.push('Z');
            }
        }
    }

    drop(index_of);
    // Spare capacity would otherwise stay allocated while the SVG is written.
    paths_by_color.shrink_to_fit();
    paths_by_color.sort_unstable_by_key(|(color, _)| *color);
    paths_by_color
}

/// Writes the SVG document for `paths` to `out`, then flushes it.
fn emit_svg<W: io::Write>(
    width: u32,
    height: u32,
    paths: PathsByColor,
    mut out: W,
) -> io::Result<()> {
    out.write_all(svg_header(width, height).as_bytes())?;

    // Regions are geometrically disjoint, so paint order does not affect the
    // rendered result: opaque paths are emitted directly, translucent ones are
    // grouped by alpha so the opacity is written once per group.
    let mut translucent_by_alpha: BTreeMap<u8, Vec<([u8; 4], String)>> = BTreeMap::new();

    for (color, (data, _)) in paths {
        if color[3] == 255 {
            write_path(&mut out, color, &data)?;
        } else {
            translucent_by_alpha
                .entry(color[3])
                .or_default()
                .push((color, data));
        }
    }

    for (a, paths) in &translucent_by_alpha {
        // 3 decimals is the minimum precision for a byte-exact alpha round-trip
        // (round(a/255 * 255) == a for all a in 1..=254).
        let opacity = f32::from(*a) / 255.0;
        write!(out, r##"<g fill-opacity="{:.3}">"##, opacity)?;
        for (color, data) in paths {
            write_path(&mut out, *color, data)?;
        }
        out.write_all(b"</g>")?;
    }

    out.write_all(b"</svg>\n")?;
    // Flush here: a `BufWriter` passed by value would otherwise flush on
    // drop, which discards the error.
    out.flush()
}

/// Writes one `<path>` element. The path data, often most of the output, goes
/// out in a single `write_all`.
fn write_path<W: io::Write>(out: &mut W, [r, g, b, _]: [u8; 4], data: &str) -> io::Result<()> {
    write!(out, r##"<path fill="#{:02x}{:02x}{:02x}" d=""##, r, g, b)?;
    out.write_all(data.as_bytes())?;
    out.write_all(b"\"/>")
}

/// Generates the SVG opening tag. The XML declaration and DOCTYPE are
/// intentionally omitted: the SVG WG discourages the DOCTYPE and no modern
/// consumer needs either.
///
/// `viewBox` makes the drawing scale with the element when it is resized (by
/// CSS, for example). `shape-rendering="crispEdges"` turns off anti-aliasing:
/// every edge lies on the pixel grid, so at 1x nothing changes, but at
/// fractional zoom anti-aliased neighbouring paths each cover part of the
/// boundary pixel and leave see-through hairline seams between them.
fn svg_header(width: u32, height: u32) -> String {
    format!(
        r#"<svg width="{width}" height="{height}" viewBox="0 0 {width} {height}" shape-rendering="crispEdges" xmlns="http://www.w3.org/2000/svg">
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use std::io::Write;

    /// Fails only the `fail_at`-th call to `write` (or the flush), and accepts
    /// every other call. A failure that is not sticky is the one a dropped
    /// error would hide: later writes succeed and the result looks fine.
    struct FailOnce {
        fail_at: usize,
        fail_flush: bool,
        calls: usize,
    }

    impl Write for FailOnce {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls - 1 == self.fail_at {
                return Err(io::Error::other("disk full"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::Error::other("disk full"));
            }
            Ok(())
        }
    }

    /// 8-bit gray, gray+alpha and RGB PNGs are widened to RGBA in place; the
    /// result must match the `image` crate's own conversion exactly.
    #[test]
    fn in_place_widening_matches_into_rgba8() {
        use image::{DynamicImage, GrayAlphaImage, GrayImage, RgbImage};

        let value = |x: u32, y: u32, c: u32| ((x * 37 + y * 101 + c * 59) % 256) as u8;
        let images = [
            DynamicImage::ImageLuma8(GrayImage::from_fn(7, 5, |x, y| {
                image::Luma([value(x, y, 0)])
            })),
            DynamicImage::ImageLumaA8(GrayAlphaImage::from_fn(7, 5, |x, y| {
                image::LumaA([value(x, y, 0), value(x, y, 1)])
            })),
            DynamicImage::ImageRgb8(RgbImage::from_fn(7, 5, |x, y| {
                image::Rgb([value(x, y, 0), value(x, y, 1), value(x, y, 2)])
            })),
        ];

        for img in images {
            let mut png = Vec::new();
            img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            let decoded =
                decode_rgba(|| ImageReader::new(Cursor::new(&png[..])).with_guessed_format())
                    .unwrap();
            assert_eq!(decoded, img.to_rgba8(), "{:?}", img.color());
        }
    }

    /// Fails each write call in turn, and the flush, so a write in `emit_svg`
    /// whose error is dropped (`let _ = write!`) makes this test fail.
    #[test]
    fn every_write_error_is_returned() {
        // Opaque and translucent pixels, so the `<g fill-opacity>` path runs too.
        let mut img = RgbaImage::from_pixel(3, 2, Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, Rgba([0, 0, 255, 128]));

        let mut counter = FailOnce {
            fail_at: usize::MAX,
            fail_flush: false,
            calls: 0,
        };
        write_rgba_image_svg(&img, &mut counter).expect("no failure injected");

        for fail_at in 0..counter.calls {
            let writer = FailOnce {
                fail_at,
                fail_flush: false,
                calls: 0,
            };
            let result = write_rgba_image_svg(&img, writer);
            assert!(result.is_err(), "write call {fail_at} failed silently");
        }

        let writer = FailOnce {
            fail_at: usize::MAX,
            fail_flush: true,
            calls: 0,
        };
        assert!(
            write_rgba_image_svg(&img, writer).is_err(),
            "flush failed silently"
        );
    }
}
