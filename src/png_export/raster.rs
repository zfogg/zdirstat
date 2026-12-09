use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use unicode_segmentation::UnicodeSegmentation;

use crate::map::AgeBand;

use super::{Rgb, path_label::PathLabel};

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

    pub fn outline(&mut self, rect: Rect, gap: u32, ink: Rgb) {
        let Some(inner) = rect.inset(gap) else { return };
        for edge in [
            Rect {
                bottom: inner.top,
                ..rect
            },
            Rect {
                top: inner.bottom,
                ..rect
            },
            Rect {
                top: inner.top,
                bottom: inner.bottom,
                right: inner.left,
                ..rect
            },
            Rect {
                top: inner.top,
                bottom: inner.bottom,
                left: inner.right,
                ..rect
            },
        ] {
            self.fill(edge, ink);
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
        self.text_units(x, y, scale, width, ink, label.graphemes(true));
    }

    pub fn path_text(
        &mut self,
        x: u32,
        y: u32,
        scale: u32,
        width: u32,
        ink: Rgb,
        label: &PathLabel,
    ) {
        self.text_units(x, y, scale, width, ink, label.units());
    }

    fn text_units<'a>(
        &mut self,
        x: u32,
        y: u32,
        scale: u32,
        width: u32,
        ink: Rgb,
        units: impl Iterator<Item = &'a str> + Clone,
    ) {
        let step = 8 * scale;
        let clipped = measured_width(units.clone(), scale) > width;
        let available = if clipped {
            width.saturating_sub(3 * step)
        } else {
            width
        };
        let mut offset = 0;
        for unit in units {
            if unit_width(unit, step) > available - offset {
                break;
            }
            for ch in unit.chars() {
                if let Some(glyph) = glyph_for(ch) {
                    self.glyph(x + offset, y, scale, ink, glyph);
                    offset += step;
                } else {
                    for ascii in ch.escape_unicode() {
                        self.glyph(x + offset, y, scale, ink, ascii_glyph(ascii));
                        offset += step;
                    }
                }
            }
        }
        if clipped && offset + 3 * step <= width {
            let dot = ascii_glyph('.');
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

fn glyph_for(ch: char) -> Option<[u8; 8]> {
    BASIC_FONTS.get(ch).or_else(|| LATIN_FONTS.get(ch))
}

fn ascii_glyph(ch: char) -> [u8; 8] {
    BASIC_FONTS
        .get(ch)
        .expect("basic font contains the escape alphabet")
}

fn unit_width(unit: &str, step: u32) -> u32 {
    unit.chars().fold(0_u32, |width, ch| {
        let cells = if glyph_for(ch).is_some() {
            1
        } else {
            ch.escape_unicode().len() as u32
        };
        width.saturating_add(cells * step)
    })
}

fn measured_width<'a>(units: impl Iterator<Item = &'a str>, scale: u32) -> u32 {
    units.fold(0_u32, |width, unit| {
        width.saturating_add(unit_width(unit, 8 * scale))
    })
}

pub(super) fn text_width(label: &str, scale: u32) -> u32 {
    measured_width(label.graphemes(true), scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_unsupported_code_points_as_readable_escapes() {
        let escaped = "e\\u{301}\\u{754c}";
        let width = escaped.len() as u32 * 8;
        assert_eq!(text_width("e\u{301}界", 1), width);
        let mut ascii = Canvas::new(width, 8, [0; 3]);
        let mut combined = Canvas::new(width, 8, [0; 3]);
        ascii.text(0, 0, 1, width, [255; 3], escaped);
        combined.text(0, 0, 1, width, [255; 3], "e\u{301}界");
        assert_eq!(ascii.pixels(), combined.pixels());
    }

    #[test]
    fn clipping_keeps_whole_graphemes_and_stays_inside_the_label_box() {
        let mut actual = Canvas::new(48, 8, [0; 3]);
        let mut expected = Canvas::new(48, 8, [0; 3]);
        actual.text(0, 0, 1, 40, [255; 3], "ae\u{301}界end");
        expected.text(0, 0, 1, 40, [255; 3], "a...");
        assert_eq!(actual.pixels(), expected.pixels());
    }
}
