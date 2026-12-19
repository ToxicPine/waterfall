//! Little-endian RGB layouts common to X11 TrueColor and PipeWire raw video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackedRgb {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
    Rgb,
    Bgr,
    Xrgb210,
    Xbgr210,
}

impl PackedRgb {
    pub fn bytes(self) -> usize {
        match self {
            Self::Rgb | Self::Bgr => 3,
            _ => 4,
        }
    }

    pub fn ten_bit(self) -> bool {
        matches!(self, Self::Xrgb210 | Self::Xbgr210)
    }

    pub fn rgb10(self, pixel: [u8; 4]) -> [u16; 3] {
        let word = u32::from_le_bytes(pixel);
        let [high, green, low] = [20, 10, 0].map(|shift| ((word >> shift) & 1023u32) as u16);
        if self == Self::Xrgb210 {
            [high, green, low]
        } else {
            [low, green, high]
        }
    }

    pub fn to_rgba(self, pixel: &mut [u8; 4]) {
        match self {
            Self::Rgba | Self::Rgb => (),
            Self::Bgra | Self::Bgr => pixel.swap(0, 2),
            Self::Rgbx => pixel[3] = 255,
            Self::Bgrx => {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            Self::Xrgb210 | Self::Xbgr210 => {
                let [r, g, b] = self.rgb10(*pixel).map(to_byte);
                *pixel = [r, g, b, 255];
            }
        }
    }
}

pub(super) fn to_byte(component: u16) -> u8 {
    ((u32::from(component) * 255 + 511) / 1023) as u8
}
