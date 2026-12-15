use image::{ImageDecoder, ImageError, ImageReader, Limits, RgbaImage};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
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
/// [`MAX_DECODE_BYTES`]. If the limit is hit, `open` is called a second time
/// to read only the header, so the error can report the image's size.
fn decode_rgba<R: BufRead + Seek>(
    open: impl Fn() -> io::Result<ImageReader<R>>,
) -> Result<RgbaImage, Box<dyn Error>> {
    let with_limits = |mut reader: ImageReader<R>| {
        let mut limits = Limits::default();
        limits.max_alloc = Some(MAX_DECODE_BYTES);
        reader.limits(limits);
        reader
    };

    match with_limits(open()?).decode() {
        Ok(img) => Ok(img.into_rgba8()),
        Err(ImageError::Limits(e)) => {
            let header = open().ok().and_then(|r| with_limits(r).into_decoder().ok());
            match header {
                Some(decoder) => {
                    let (width, height) = decoder.dimensions();
                    Err(Box::new(ImageTooLargeError {
                        width,
                        height,
                        required_bytes: decoder.total_bytes(),
                        limit_bytes: MAX_DECODE_BYTES,
                    }))
                }
                None => Err(Box::new(ImageError::Limits(e))),
            }
        }
        Err(e) => Err(Box::new(e)),
    }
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
/// written to it (so later subpaths can use a shorter relative moveto).
type PathsByColor = BTreeMap<[u8; 4], (String, (i32, i32))>;

/// Emits the SVG into memory, reserving roughly its final size up front.
fn paths_to_string(width: u32, height: u32, paths: PathsByColor) -> String {
    // Path data plus `<path fill="#rrggbb" d="..."/>` per color, the header,
    // and slack for the `<g fill-opacity>` groups.
    let estimate = paths.values().map(|(d, _)| d.len() + 25).sum::<usize>() + 256;
    let mut out = Vec::with_capacity(estimate);
    emit_svg(width, height, paths, &mut out).expect("writing to a Vec<u8> cannot fail");
    String::from_utf8(out).expect("SVG output is ASCII")
}

/// Flood-fills each contiguous region of identical color and traces its
/// boundary into compact path data, accumulated per color.
fn collect_paths(img: &RgbaImage) -> PathsByColor {
    let width = img.width();
    let height = img.height();

    let raw = img.as_raw();
    let get_rgba = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        [raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]
    };

    let mut visited = vec![false; (width * height) as usize];

    let edges_offsets = [
        ((-1, 0), ((0, 0), (0, 1))),
        ((0, 1), ((0, 1), (1, 1))),
        ((1, 0), ((1, 1), (1, 0))),
        ((0, -1), ((1, 0), (0, 0))),
    ];

    use std::fmt::Write;

    let mut queue = Vec::new();
    let mut current_edges = Vec::new();
    let mut used = Vec::new();
    let mut piece = Vec::new();
    // BTreeMap keeps emission order deterministic across runs so snapshot
    // tests stay stable.
    let mut paths_by_color = PathsByColor::new();

    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) as usize;
            if visited[idx] {
                continue;
            }

            let colors = get_rgba(x, y);
            if colors[3] == 0 {
                visited[idx] = true;
                continue;
            }

            queue.clear();
            queue.push((x as i32, y as i32));
            visited[idx] = true;

            current_edges.clear();

            while let Some(here) = queue.pop() {
                for &(offset, (start_offset, end_offset)) in &edges_offsets {
                    let nx = here.0 + offset.0;
                    let ny = here.1 + offset.1;

                    let is_boundary;

                    if nx < 0 || nx >= width as i32 || ny < 0 || ny >= height as i32 {
                        is_boundary = true;
                    } else {
                        let nx_u = nx as u32;
                        let ny_u = ny as u32;

                        if get_rgba(nx_u, ny_u) == colors {
                            is_boundary = false;
                            let n_idx = (ny_u * width + nx_u) as usize;
                            if !visited[n_idx] {
                                visited[n_idx] = true;
                                queue.push((nx, ny));
                            }
                        } else {
                            is_boundary = true;
                        }
                    }

                    if is_boundary {
                        let start = (here.0 + start_offset.0, here.1 + start_offset.1);
                        let end = (here.0 + end_offset.0, here.1 + end_offset.1);
                        current_edges.push((start, end));
                    }
                }
            }

            if current_edges.is_empty() {
                continue;
            }

            current_edges.sort_unstable();

            used.clear();
            used.resize(current_edges.len(), false);

            let directions = [(0, 1), (1, 0), (0, -1), (-1, 0)];
            let (buf, last_start) = paths_by_color.entry(colors).or_default();

            for i in 0..current_edges.len() {
                if used[i] {
                    continue;
                }
                used[i] = true;
                let first_edge = current_edges[i];

                piece.clear();
                piece.push(first_edge.0);
                piece.push(first_edge.1);

                loop {
                    let last_point = *piece.last().unwrap();
                    let mut found = false;

                    for &direction in &directions {
                        let next_point = (last_point.0 + direction.0, last_point.1 + direction.1);
                        let next_edge = (last_point, next_point);

                        if let Ok(idx) = current_edges.binary_search(&next_edge)
                            && !used[idx]
                        {
                            used[idx] = true;

                            if piece.len() >= 2 {
                                let prev_direction = (
                                    piece[piece.len() - 1].0 - piece[piece.len() - 2].0,
                                    piece[piece.len() - 1].1 - piece[piece.len() - 2].1,
                                );
                                if prev_direction == direction {
                                    piece.pop();
                                }
                            }
                            piece.push(next_point);
                            found = true;
                            break;
                        }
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
