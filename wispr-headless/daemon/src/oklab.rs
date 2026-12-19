//! D65 sRGB ↔ OKLab, using Björn Ottosson's published matrices.
//! Alpha stays separate from perceptual colour interpolation.
#[derive(Clone, Copy)]
pub struct Lab(f64, f64, f64);

impl Lab {
    pub fn from_rgb(rgb: [u8; 3]) -> Self {
        let [r, g, b] = rgb.map(|channel| {
            let v = f64::from(channel) / 255.;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        });
        let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
        let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
        let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
        Self(
            0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
            1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
            0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
        )
    }

    pub fn mix(self, other: Self, t: f64) -> Self {
        let lerp = |a: f64, b: f64| a + (b - a) * t;
        Self(
            lerp(self.0, other.0),
            lerp(self.1, other.1),
            lerp(self.2, other.2),
        )
    }

    pub fn rgba(self, alpha: u8) -> [u8; 4] {
        let Self(light, a, b) = self;
        let l = (light + 0.3963377774 * a + 0.2158037573 * b).powi(3);
        let m = (light - 0.1055613458 * a - 0.0638541728 * b).powi(3);
        let s = (light - 0.0894841775 * a - 1.291485548 * b).powi(3);
        let encode = |v: f64| {
            let c = if v <= 0.0031308 {
                12.92 * v
            } else {
                1.055 * v.powf(1. / 2.4) - 0.055
            };
            (255. * c).round() as u8
        };
        [
            encode(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
            encode(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
            encode(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
            alpha,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn perceptual_midpoint_and_srgb_endpoints() {
        let black = Lab::from_rgb([0; 3]);
        assert_eq!(
            black.mix(Lab::from_rgb([255; 3]), 0.5).rgba(128),
            [99, 99, 99, 128]
        );
        for rgb in [[200, 20, 20], [74, 222, 128], [255, 92, 92], [0, 0, 255]] {
            assert_eq!(Lab::from_rgb(rgb).rgba(255)[..3], rgb);
        }
    }
}
