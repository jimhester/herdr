//! Sixel encoding of already-clipped surface image pieces for terminals without Kitty
//! graphics. Pure functions: pixels in, DCS bytes out. Redraw policy lives in the client.

use std::io::Cursor;
use std::sync::Arc;

use ratatui::layout::Rect;

use super::{clipped_placement, HostPlacement};
use crate::ghostty::KittyImageFormat;

/// Palette: 6x6x6 colour cube (0..216) followed by a 16-step grey ramp (216..232).
const CUBE_COLORS: usize = 216;
const PALETTE_SIZE: usize = CUBE_COLORS + 16;
const TRANSPARENT: u8 = u8::MAX;
const MAX_DECODED_PIXELS: u64 = 64 * 1024 * 1024;

/// Everything that determines a piece's pixels and position. Two equal keys draw
/// identical sixel output, so the client compares keys instead of pixel data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SixelPieceKey {
    pub(crate) rect: Rect,
    cell_width: u32,
    cell_height: u32,
    format: KittyImageFormat,
    image_width: u32,
    image_height: u32,
    data_len: usize,
    data_fingerprint: u64,
    source_x: u32,
    source_y: u32,
    source_width: u32,
    source_height: u32,
    x_offset: u32,
    y_offset: u32,
}

/// One visible image rectangle in screen cells, with the shared source pixels.
#[derive(Debug, Clone)]
pub(crate) struct SixelPiece {
    pub(crate) key: SixelPieceKey,
    data: Arc<[u8]>,
}

/// Builds a piece from a host placement, or `None` while the pixels are not local
/// yet or the placement is entirely clipped away.
pub(super) fn piece_from_placement(placement: &HostPlacement) -> Option<SixelPiece> {
    let data = Arc::clone(placement.raw_data.as_ref()?);
    let (clipped, _) = clipped_placement(placement)?;
    let cols = u16::try_from(clipped.cols).ok()?;
    let rows = u16::try_from(clipped.rows).ok()?;
    Some(SixelPiece {
        key: SixelPieceKey {
            rect: Rect::new(clipped.x, clipped.y, cols, rows),
            cell_width: placement.cell_size.width_px,
            cell_height: placement.cell_size.height_px,
            format: placement.placement.format,
            image_width: placement.placement.image_width,
            image_height: placement.placement.image_height,
            data_len: placement.placement.data_len,
            data_fingerprint: placement.placement.data_fingerprint,
            source_x: clipped.source_x,
            source_y: clipped.source_y,
            source_width: clipped.source_width,
            source_height: clipped.source_height,
            x_offset: clipped.x_offset,
            y_offset: clipped.y_offset,
        },
        data,
    })
}

struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

fn decode(format: KittyImageFormat, width: u32, height: u32, data: &[u8]) -> Option<Rgba> {
    let pixel_count = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 || pixel_count > MAX_DECODED_PIXELS {
        return None;
    }
    let pixel_count = usize::try_from(pixel_count).ok()?;
    match format {
        KittyImageFormat::Rgba => Some(Rgba {
            width,
            height,
            pixels: data.get(..pixel_count.checked_mul(4)?)?.to_vec(),
        }),
        KittyImageFormat::Rgb => {
            let rgb = data.get(..pixel_count.checked_mul(3)?)?;
            let mut pixels = Vec::with_capacity(pixel_count * 4);
            for chunk in rgb.chunks_exact(3) {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            Some(Rgba {
                width,
                height,
                pixels,
            })
        }
        KittyImageFormat::Png => decode_png(data),
    }
}

fn decode_png(data: &[u8]) -> Option<Rgba> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if u64::from(info.width) * u64::from(info.height) > MAX_DECODED_PIXELS {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer).ok()?;
    let (width, height) = (frame.width, frame.height);
    let buffer = buffer.get(..frame.buffer_size())?;
    let pixel_count = usize::try_from(u64::from(width) * u64::from(height)).ok()?;
    let mut pixels = Vec::with_capacity(pixel_count * 4);
    match frame.color_type {
        png::ColorType::Rgba => pixels.extend_from_slice(buffer),
        png::ColorType::Rgb => {
            for chunk in buffer.chunks_exact(3) {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for chunk in buffer.chunks_exact(2) {
                pixels.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &gray in buffer {
                pixels.extend_from_slice(&[gray, gray, gray, 255]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    (pixels.len() == pixel_count * 4).then_some(Rgba {
        width,
        height,
        pixels,
    })
}

/// Nearest palette entry for an opaque colour: the closer of the cube and grey ramp.
fn quantize(r: u8, g: u8, b: u8) -> u8 {
    let level = |c: u8| (u16::from(c) + 25) / 51;
    let (qr, qg, qb) = (level(r), level(g), level(b));
    let distance = |ar: i32, ag: i32, ab: i32| {
        let (dr, dg, db) = (ar - i32::from(r), ag - i32::from(g), ab - i32::from(b));
        dr * dr + dg * dg + db * db
    };
    let cube_error = distance(i32::from(qr) * 51, i32::from(qg) * 51, i32::from(qb) * 51);
    let average = (u16::from(r) + u16::from(g) + u16::from(b)) / 3;
    let grey = ((average + 8) / 17).min(15);
    let grey_value = i32::from(grey) * 17;
    let grey_error = distance(grey_value, grey_value, grey_value);
    if grey_error < cube_error {
        (CUBE_COLORS as u8) + grey as u8
    } else {
        (qr * 36 + qg * 6 + qb) as u8
    }
}

fn palette_percent(index: usize) -> (u32, u32, u32) {
    let percent = |level: usize| (level * 100 / 255) as u32;
    if index < CUBE_COLORS {
        (
            percent(index / 36 * 51),
            percent(index / 6 % 6 * 51),
            percent(index % 6 * 51),
        )
    } else {
        let grey = percent((index - CUBE_COLORS) * 17);
        (grey, grey, grey)
    }
}

fn quantize_pixel(pixel: &[u8]) -> u8 {
    if pixel[3] < 128 {
        TRANSPARENT
    } else {
        quantize(pixel[0], pixel[1], pixel[2])
    }
}

/// Encodes straight RGBA as a sixel image; alpha below 128 stays unpainted.
#[cfg(test)]
pub(crate) fn encode_sixel(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let indices = rgba.chunks_exact(4).map(quantize_pixel).collect::<Vec<_>>();
    encode_indexed(&indices, width as usize, height as usize)
}

fn push_run(out: &mut Vec<u8>, byte: u8, count: usize) {
    if count > 3 {
        out.push(b'!');
        out.extend_from_slice(count.to_string().as_bytes());
        out.push(byte);
    } else {
        out.extend(std::iter::repeat_n(byte, count));
    }
}

fn encode_indexed(indices: &[u8], width: usize, height: usize) -> Vec<u8> {
    debug_assert_eq!(indices.len(), width * height);
    let mut out = Vec::with_capacity(64 + width * height / 8);
    out.extend_from_slice(b"\x1bP0;1;0q\"1;1;");
    out.extend_from_slice(format!("{width};{height}").as_bytes());

    let mut used = [false; PALETTE_SIZE];
    for &index in indices {
        if index != TRANSPARENT {
            used[usize::from(index)] = true;
        }
    }
    for (index, _) in used.iter().enumerate().filter(|(_, used)| **used) {
        let (r, g, b) = palette_percent(index);
        out.extend_from_slice(format!("#{index};2;{r};{g};{b}").as_bytes());
    }

    let mut columns = vec![0u8; PALETTE_SIZE * width];
    let bands = height.div_ceil(6);
    for band in 0..bands {
        let mut present = [false; PALETTE_SIZE];
        let top = band * 6;
        for dy in 0..6.min(height - top) {
            let row = &indices[(top + dy) * width..(top + dy + 1) * width];
            for (x, &index) in row.iter().enumerate() {
                if index != TRANSPARENT {
                    let index = usize::from(index);
                    columns[index * width + x] |= 1 << dy;
                    present[index] = true;
                }
            }
        }
        let mut first = true;
        for index in (0..PALETTE_SIZE).filter(|index| present[*index]) {
            if !first {
                out.push(b'$');
            }
            first = false;
            out.extend_from_slice(format!("#{index}").as_bytes());
            let column = &mut columns[index * width..(index + 1) * width];
            let len = column
                .iter()
                .rposition(|bits| *bits != 0)
                .map_or(0, |i| i + 1);
            let mut x = 0;
            while x < len {
                let byte = 63 + column[x];
                let run = column[x..len]
                    .iter()
                    .take_while(|bits| 63 + **bits == byte)
                    .count();
                push_run(&mut out, byte, run);
                x += run;
            }
            column.fill(0);
        }
        if band + 1 < bands {
            out.push(b'-');
        }
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Renders a piece to sixel, showing at most `max_rows` of its cell rows (the rest is
/// cropped from the bottom, keeping scale). `None` when nothing can be drawn.
pub(crate) fn render(piece: &SixelPiece, max_rows: u16) -> Option<Vec<u8>> {
    let key = &piece.key;
    let rows = key.rect.height.min(max_rows);
    if rows == 0 || key.rect.width == 0 || key.cell_width == 0 || key.cell_height == 0 {
        return None;
    }
    let image = decode(key.format, key.image_width, key.image_height, &piece.data)?;
    let source_x = key.source_x.min(image.width.saturating_sub(1));
    let source_y = key.source_y.min(image.height.saturating_sub(1));
    let source_width = key.source_width.clamp(1, image.width - source_x);
    let source_height = key.source_height.clamp(1, image.height - source_y);

    let canvas_width = u32::from(key.rect.width) * key.cell_width;
    let canvas_height = u32::from(rows) * key.cell_height;
    let full_height = u32::from(key.rect.height) * key.cell_height;
    // The leading pixel offset shrinks the image inside its cells.
    let target_width = canvas_width.saturating_sub(key.x_offset);
    let target_height = full_height.saturating_sub(key.y_offset);
    if target_width == 0 || target_height == 0 {
        return None;
    }
    let draw_height = target_height.min(canvas_height.saturating_sub(key.y_offset));

    let mut indices = vec![TRANSPARENT; canvas_width as usize * canvas_height as usize];
    let sample = |dest: u32, target: u32, origin: u32, span: u32| {
        origin + ((u64::from(dest) * 2 + 1) * u64::from(span) / (2 * u64::from(target))) as u32
    };
    for y in 0..draw_height {
        let sy = sample(y, target_height, source_y, source_height);
        let row_start = (key.y_offset + y) as usize * canvas_width as usize + key.x_offset as usize;
        for x in 0..target_width {
            let sx = sample(x, target_width, source_x, source_width);
            let at = (sy as usize * image.width as usize + sx as usize) * 4;
            indices[row_start + x as usize] = quantize_pixel(&image.pixels[at..at + 4]);
        }
    }
    Some(encode_indexed(
        &indices,
        canvas_width as usize,
        canvas_height as usize,
    ))
}

/// A solid-colour 1x1 RGBA image stretched over `rect` with 2x2-pixel cells.
#[cfg(test)]
pub(crate) fn test_piece(rect: Rect, color: [u8; 4], fingerprint: u64) -> SixelPiece {
    let mut piece = tests::piece(color.to_vec(), (1, 1), (0, 0, 1, 1), rect, (2, 2));
    piece.key.data_fingerprint = fingerprint;
    piece
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn piece(
        pixels: Vec<u8>,
        image: (u32, u32),
        source: (u32, u32, u32, u32),
        rect: Rect,
        cell: (u32, u32),
    ) -> SixelPiece {
        SixelPiece {
            key: SixelPieceKey {
                rect,
                cell_width: cell.0,
                cell_height: cell.1,
                format: KittyImageFormat::Rgba,
                image_width: image.0,
                image_height: image.1,
                data_len: pixels.len(),
                data_fingerprint: 1,
                source_x: source.0,
                source_y: source.1,
                source_width: source.2,
                source_height: source.3,
                x_offset: 0,
                y_offset: 0,
            },
            data: Arc::from(pixels),
        }
    }

    #[test]
    fn tiny_image_encodes_exact_bytes() {
        // 2x7: left column red, right column blue in row 0 only (rest transparent).
        let mut rgba = Vec::new();
        for y in 0..7 {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
            if y == 0 {
                rgba.extend_from_slice(&[0, 0, 255, 255]);
            } else {
                rgba.extend_from_slice(&[0, 255, 0, 0]);
            }
        }
        assert_eq!(
            encode_sixel(&rgba, 2, 7),
            b"\x1bP0;1;0q\"1;1;2;7#5;2;0;0;100#180;2;100;0;0#5?@$#180~-#180@\x1b\\".to_vec()
        );
    }

    #[test]
    fn long_runs_use_repeat_introducer() {
        let rgba = [255u8, 0, 0, 255].repeat(10);
        assert_eq!(
            encode_sixel(&rgba, 10, 1),
            b"\x1bP0;1;0q\"1;1;10;1#180;2;100;0;0#180!10@\x1b\\".to_vec()
        );
    }

    #[test]
    fn translucent_pixels_are_not_painted() {
        let rgba = [255, 0, 0, 127, 255, 0, 0, 128];
        assert_eq!(
            encode_sixel(&rgba, 2, 1),
            b"\x1bP0;1;0q\"1;1;2;1#180;2;100;0;0#180?@\x1b\\".to_vec()
        );
        let invisible = [255, 0, 0, 0];
        assert_eq!(
            encode_sixel(&invisible, 1, 1),
            b"\x1bP0;1;0q\"1;1;1;1\x1b\\".to_vec()
        );
    }

    #[test]
    fn greys_use_the_grey_ramp_and_primaries_use_the_cube() {
        assert_eq!(quantize(0, 0, 0), 0);
        assert_eq!(quantize(255, 255, 255), 215);
        assert_eq!(quantize(17, 17, 17), CUBE_COLORS as u8 + 1);
        assert_eq!(quantize(0, 255, 0), 30);
    }

    #[test]
    fn render_crops_to_the_source_rect() {
        // 4x2 image; the right half is blue, the left half is red.
        let mut pixels = Vec::new();
        for _ in 0..2 {
            pixels.extend_from_slice(&[255, 0, 0, 255].repeat(2));
            pixels.extend_from_slice(&[0, 0, 255, 255].repeat(2));
        }
        let cropped = piece(
            pixels.clone(),
            (4, 2),
            (2, 0, 2, 2),
            Rect::new(3, 1, 1, 1),
            (2, 2),
        );
        let blue = [0, 0, 255, 255].repeat(4);
        assert_eq!(render(&cropped, 1), Some(encode_sixel(&blue, 2, 2)));
        let left = piece(pixels, (4, 2), (0, 0, 2, 2), Rect::new(3, 1, 1, 1), (2, 2));
        let red = [255, 0, 0, 255].repeat(4);
        assert_eq!(render(&left, 1), Some(encode_sixel(&red, 2, 2)));
    }

    #[test]
    fn render_resizes_nearest_neighbour_and_honors_offsets() {
        // 2x1 image (red, blue) stretched across 1 cell of 4x2 with a 2px x offset
        // and a 1px y offset: drawn area 2x1 at (2, 1).
        let pixels = vec![255, 0, 0, 255, 0, 0, 255, 255];
        let mut offset = piece(pixels, (2, 1), (0, 0, 2, 1), Rect::new(0, 0, 1, 1), (4, 2));
        offset.key.x_offset = 2;
        offset.key.y_offset = 1;
        let mut canvas = vec![0u8; 4 * 2 * 4];
        canvas[(4 + 2) * 4..(4 + 2) * 4 + 4].copy_from_slice(&[255, 0, 0, 255]);
        canvas[(4 + 3) * 4..(4 + 3) * 4 + 4].copy_from_slice(&[0, 0, 255, 255]);
        assert_eq!(render(&offset, 1), Some(encode_sixel(&canvas, 4, 2)));
    }

    #[test]
    fn render_truncates_rows_from_the_bottom_without_rescaling() {
        // 1x2 image (top red, bottom blue) over a 1x2 cell block of 1x2 px cells.
        let pixels = vec![
            255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        let tall = piece(pixels, (1, 4), (0, 0, 1, 4), Rect::new(0, 0, 1, 2), (1, 2));
        let top_only = [255, 0, 0, 255].repeat(2);
        assert_eq!(render(&tall, 1), Some(encode_sixel(&top_only, 1, 2)));
        assert_eq!(render(&tall, 0), None);
    }

    #[test]
    fn png_pixels_decode_to_sixel() {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0]).unwrap();
        }
        let mut png = piece(
            png_bytes,
            (1, 1),
            (0, 0, 1, 1),
            Rect::new(0, 0, 1, 1),
            (1, 1),
        );
        png.key.format = KittyImageFormat::Png;
        assert_eq!(render(&png, 1), Some(encode_sixel(&[255, 0, 0, 255], 1, 1)));
    }
}
