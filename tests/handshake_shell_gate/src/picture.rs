//! A picture read back from the graphics card, and what is asked of it.

use handshake_shell_surface::FrameReadback;
use handshake_vulkan_renderer::AttachmentFormat;
use kumihimo_ui::geom::Rect;

pub fn first([red, green, blue, _]: [u8; 4]) -> [u8; 3] {
    [red, green, blue]
}

pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Three bytes for each pixel.
    pub rgb: Vec<u8>,
}

impl Picture {
    pub fn read(shot: &FrameReadback) -> Self {
        let blue_first = matches!(shot.format, AttachmentFormat::Bgra8Unorm | AttachmentFormat::Bgra8Srgb);
        let rgb = shot.texels.chunks_exact(4).flat_map(|t| if blue_first { [t[2], t[1], t[0]] } else { [t[0], t[1], t[2]] });
        Self { width: shot.extent.width, height: shot.extent.height, rgb: rgb.collect() }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().map_err(|error| error.to_string())?;
        let mut data = vec![0; reader.output_buffer_size().ok_or("no size")?];
        let info = reader.next_frame(&mut data).map_err(|error| error.to_string())?;
        let samples = info.color_type.samples();
        let rgb = data[..info.buffer_size()].chunks_exact(samples).flat_map(|t| [t[0], t[1 % samples], t[2 % samples]]);
        Ok(Self { width: info.width, height: info.height, rgb: rgb.collect() })
    }

    /// Keep it beside the run's output, for whoever wants to look.
    pub fn save(&self, name: &str) {
        let path = std::path::Path::new(&crate::setting("HSK_DIR")).join(format!("{name}.png"));
        let written = std::fs::File::create(path).map_err(|error| error.to_string()).and_then(|file| {
            let mut encoder = png::Encoder::new(file, self.width, self.height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.write_header().and_then(|mut writer| writer.write_image_data(&self.rgb)).map_err(|error| error.to_string())
        });
        if let Err(error) = written {
            crate::fact("picture not saved", error);
        }
    }

    pub fn at(&self, x: u32, y: u32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 3;
        self.rgb.get(at..at + 3).map_or([0; 3], |t| [t[0], t[1], t[2]])
    }

    fn apart(a: [u8; 3], b: [u8; 3]) -> bool {
        a.iter().zip(b).any(|(a, b)| a.abs_diff(b) > 40)
    }

    /// The pixel rows and columns of a logical rectangle.
    fn pixels(&self, rect: Rect, scale: f32) -> (std::ops::Range<u32>, std::ops::Range<u32>) {
        let edge = |v: f32, limit: u32| ((v * scale).round().max(0.0) as u32).min(limit);
        (edge(rect.x0, self.width)..edge(rect.x1, self.width), edge(rect.y0, self.height)..edge(rect.y1, self.height))
    }

    /// Whether some row of `rect` is drawn from its left to its right edge: an underline, never letters alone.
    pub fn has_line(&self, rect: Rect, scale: f32, ground: [u8; 3]) -> bool {
        let (columns, mut rows) = self.pixels(rect, scale);
        let columns = columns.start + 1..columns.end.saturating_sub(1);
        columns.len() > 8 && rows.any(|y| columns.clone().all(|x| Self::apart(self.at(x, y), ground)))
    }

    /// How many pixels of `rect` are not the ground.
    pub fn drawn(&self, rect: Rect, scale: f32, ground: [u8; 3]) -> usize {
        let (columns, rows) = self.pixels(rect, scale);
        rows.map(|y| columns.clone().filter(|x| Self::apart(self.at(*x, y), ground)).count()).sum()
    }

    /// The pixels that differ from `other`, inside and outside of `rect`.
    pub fn changes(&self, other: &Self, rect: Rect, scale: f32) -> (usize, usize) {
        let (columns, rows) = self.pixels(rect, scale);
        let (mut inside, mut outside) = (0, 0);
        for y in 0..self.height {
            for x in 0..self.width {
                if self.at(x, y) != other.at(x, y) {
                    *if columns.contains(&x) && rows.contains(&y) { &mut inside } else { &mut outside } += 1;
                }
            }
        }
        (inside, outside)
    }

    pub fn count(&self, color: [u8; 3]) -> usize {
        self.rgb.chunks_exact(3).filter(|t| *t == color).count()
    }
}
