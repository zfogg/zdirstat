use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::map::AgeBand;

use super::Rgb;

#[derive(Clone, Copy)]
pub(super) struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Rect {
    pub fn width(self) -> u32 {
        self.right - self.left
    }

    pub fn height(self) -> u32 {
        self.bottom - self.top
    }

    pub fn inset(self, gap: u32) -> Option<Self> {
        (self.width() > 2 * gap && self.height() > 2 * gap).then(|| Self {
            left: self.left + gap,
            top: self.top + gap,
            right: self.right - gap,
            bottom: self.bottom - gap,
        })
    }
}

pub(super) struct Canvas {
    width: usize,
    pixels: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32, color: Rgb) -> Self {
        let width = width as usize;
        let mut pixels = vec![0; width * height as usize * 3];
        for pixel in pixels.as_chunks_mut::<3>().0 {
            *pixel = color;
        }
        Self { width, pixels }
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    fn put(&mut self, x: u32, y: u32, color: Rgb) {
        let offset = (y as usize * self.width + x as usize) * 3;
        self.pixels[offset..offset + 3].copy_from_slice(&color);
    }

    pub fn fill(&mut self, rect: Rect, color: Rgb) {
        for y in rect.top..rect.bottom {
            let row = y as usize * self.width;
            for pixel in self.pixels
                [(row + rect.left as usize) * 3..(row + rect.right as usize) * 3]
                .as_chunks_mut::<3>()
                .0
            {
                *pixel = color;
            }
        }
    }

    pub fn pattern(&mut self, rect: Rect, band: AgeBand, scale: u32, ink: Rgb) {
        for y in rect.top..rect.bottom {
            for x in rect.left..rect.right {
                let column = (x - rect.left) / scale;
                let row = (y - rect.top) / scale;
                let marked = match band {
                    AgeBand::Recent => (column + row).is_multiple_of(4),
                    AgeBand::Middle => (column + row).is_multiple_of(8),
                    AgeBand::Old => row % 4 == 2 && column % 4 == 2,
                    AgeBand::Unknown => row == 3 && column % 6 < 3,
                };
                if marked {
                    self.put(x, y, ink);
                }
            }
        }
    }

    pub fn text(&mut self, x: u32, y: u32, scale: u32, width: u32, ink: Rgb, label: &str) {
        let step = 8 * scale;
        let clipped = text_width(label, scale) > width;
        let available = if clipped {
            width.saturating_sub(3 * step)
        } else {
            width
        };
        let mut offset = 0;
        for grapheme in label.graphemes(true) {
            let advance = cells(grapheme) * step;
            if offset + advance > available {
                break;
            }
            let glyph = grapheme
                .chars()
                .next()
                .filter(|_| cells(grapheme) == 1)
                .and_then(|ch| BASIC_FONTS.get(ch).or_else(|| LATIN_FONTS.get(ch)))
                .unwrap_or([0x7e, 0x42, 0x42, 0x42, 0x42, 0x42, 0x7e, 0]);
            self.glyph(x + offset + (advance - step) / 2, y, scale, ink, glyph);
            offset += advance;
        }
        if clipped && offset + 3 * step <= width {
            let dot = BASIC_FONTS.get('.').expect("basic font contains a period");
            for index in 0..3 {
                self.glyph(x + offset + index * step, y, scale, ink, dot);
            }
        }
    }

    fn glyph(&mut self, x: u32, y: u32, scale: u32, ink: Rgb, glyph: [u8; 8]) {
        for (row, bits) in glyph.into_iter().enumerate() {
            for column in 0..8 {
                if bits & (1 << column) != 0 {
                    let left = x + column * scale;
                    let top = y + row as u32 * scale;
                    self.fill(
                        Rect {
                            left,
                            top,
                            right: left + scale,
                            bottom: top + scale,
                        },
                        ink,
                    );
                }
            }
        }
    }
}

fn cells(grapheme: &str) -> u32 {
    grapheme.width().clamp(1, 2) as u32
}

pub(super) fn text_width(label: &str, scale: u32) -> u32 {
    label.graphemes(true).fold(0_u32, |width, grapheme| {
        width.saturating_add(cells(grapheme) * 8 * scale)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combining_text_shares_one_cell_and_wide_fallback_uses_two() {
        assert_eq!(text_width("e\u{301}界", 1), 24);
        let mut base = Canvas::new(24, 8, [0; 3]);
        let mut combined = Canvas::new(24, 8, [0; 3]);
        base.text(0, 0, 1, 24, [255; 3], "e界");
        combined.text(0, 0, 1, 24, [255; 3], "e\u{301}界");
        assert_eq!(base.pixels(), combined.pixels());
        assert_eq!(&combined.pixels()[13 * 3..14 * 3], &[255; 3]);
        assert_eq!(&combined.pixels()[23 * 3..24 * 3], &[0; 3]);
    }

    #[test]
    fn clipping_keeps_whole_graphemes_and_stays_inside_the_label_box() {
        let mut actual = Canvas::new(48, 8, [0; 3]);
        let mut expected = Canvas::new(48, 8, [0; 3]);
        actual.text(0, 0, 1, 40, [255; 3], "e\u{301}界end");
        expected.text(0, 0, 1, 40, [255; 3], "e...");
        assert_eq!(actual.pixels(), expected.pixels());
    }
}
