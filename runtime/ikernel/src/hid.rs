// SPDX-License-Identifier: GPL-3.0-or-later
//! Environmental sensor records received on the panel link and their IOKit event data.

pub(super) const SENSORS: [Sensor; 3] = [
    Sensor { id: 6, name: b"ambient-light", product: b"Ambient Light Sensor", page: 0xff00, usage: 4, mask: 1 },
    Sensor { id: 7, name: b"proximity", product: b"Proximity Sensor", page: 0xff00, usage: 8, mask: 2 },
    Sensor { id: 8, name: b"barometer", product: b"Barometer", page: 0x20, usage: 0x31, mask: 4 },
];

#[derive(Clone, Copy)]
pub(super) struct Sensor {
    pub id: u32,
    pub name: &'static [u8],
    pub product: &'static [u8],
    pub page: u32,
    pub usage: u32,
    pub mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Sample {
    Light { lux: f32, clear: u32, infrared: u32 },
    Proximity { near: bool },
    Pressure { pascals: f32 },
}

impl Sample {
    pub(super) fn decode(id: u32, x: f32, y: f32, z: f32) -> Option<Self> {
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return None;
        }
        match id {
            6 if (0.0..=100_000.0).contains(&x) => Some(Self::Light { lux: x, clear: y as u32, infrared: z as u32 }),
            7 if x == 0.0 || x == 1.0 => Some(Self::Proximity { near: x != 0.0 }),
            8 if x > 0.0 => Some(Self::Pressure { pascals: x }),
            _ => None,
        }
    }

    pub(super) fn sensor(self) -> &'static Sensor {
        match self {
            Self::Light { .. } => &SENSORS[0],
            Self::Proximity { .. } => &SENSORS[1],
            Self::Pressure { .. } => &SENSORS[2],
        }
    }

    pub(super) fn event_type(self) -> u32 {
        match self {
            Self::Light { .. } => 12,
            Self::Proximity { .. } => 14,
            Self::Pressure { .. } => 31,
        }
    }

    /// Encode IOHIDEventData after the 28-byte queue header. These sizes and field offsets come from
    /// 24B156 IOKit's event constructors and float accessor, including the double illuminance field.
    pub(super) fn event_data(self, sequence: u32, out: &mut [u8; 80]) -> usize {
        out.fill(0);
        let size = match self {
            Self::Light { lux, clear, infrared } => {
                let level = lux as u32;
                let channel0 = if clear == 0 { level } else { clear };
                out[16..20].copy_from_slice(&level.to_le_bytes());
                out[20..24].copy_from_slice(&channel0.to_le_bytes());
                out[24..28].copy_from_slice(&infrared.to_le_bytes());
                out[72..80].copy_from_slice(&f64::from(lux).to_le_bytes());
                80
            }
            Self::Proximity { near } => {
                // A 16-bit detection mask (LargeBodyContact | Receiver), a 16-bit subtype (level = 0), and a level.
                out[16..18].copy_from_slice(&(if near { 0x42u16 } else { 0 }).to_le_bytes());
                out[20..24].copy_from_slice(&u32::from(near).to_le_bytes());
                24
            }
            Self::Pressure { pascals } => {
                let kpa_fixed = (f64::from(pascals) * (65_536.0 / 1000.0)) as i32;
                out[16..20].copy_from_slice(&kpa_fixed.to_le_bytes());
                out[20..24].copy_from_slice(&sequence.to_le_bytes());
                24
            }
        };
        out[..4].copy_from_slice(&(size as u32).to_le_bytes());
        out[4..8].copy_from_slice(&self.event_type().to_le_bytes());
        out[8..12].copy_from_slice(&0x11u32.to_le_bytes()); // kIOHIDEventOptionIsAbsolute | kIOHIDEventOptionIsBuiltIn
        size
    }
}

pub(super) const PEN_FLAG_IN_RANGE: u32 = 1 << 0;
pub(super) const PEN_FLAG_TOUCH: u32 = 1 << 1;
pub(super) const PEN_FLAG_BARREL: u32 = 1 << 2;
pub(super) const PEN_FLAG_ERASER: u32 = 1 << 3;

/// Maximum tip pressure matching `AccurateMaxDigitizerPressureValue = 500` on the pencil digitizer service
/// (UIKit computes `force = tip_pressure / 120.0`, yielding `0.0..4.17` like Apple Pencil).
pub(super) const PEN_MAX_PRESSURE: f64 = 500.0;
/// Minimum hover height Z (`1 / 255`): UIKit's `__UIEventHIDPencilMaximumPositionZForEvent` drops hover if Z == 0.0.
pub(super) const PEN_MIN_HOVER_Z: f64 = 1.0 / 255.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct StylusSample {
    pub in_range: bool,
    pub touch: bool,
    pub barrel: bool,
    pub eraser: bool,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub pressure: f64,
    pub altitude: f64,
    pub azimuth: f64,
}

impl StylusSample {
    pub(super) fn decode(
        flags: u32,
        x: f32,
        y: f32,
        pressure: f32,
        distance: f32,
        tilt_x: f32,
        tilt_y: f32,
    ) -> Option<Self> {
        if !x.is_finite() || !y.is_finite() || !pressure.is_finite() || !distance.is_finite() {
            return None;
        }
        let in_range = (flags & PEN_FLAG_IN_RANGE) != 0;
        let touch = in_range && (flags & PEN_FLAG_TOUCH) != 0;
        let barrel = in_range && (flags & PEN_FLAG_BARREL) != 0;
        let eraser = in_range && (flags & PEN_FLAG_ERASER) != 0;
        let (altitude, azimuth) = if in_range { polar_from_tilt_deg(tilt_x, tilt_y) } else { (0.0, 0.0) };
        let z = if in_range && !touch { f64::from(distance).clamp(PEN_MIN_HOVER_Z, 1.0) } else { 0.0 };
        let tip_pressure = if touch { f64::from(pressure).clamp(0.0, 1.0) * PEN_MAX_PRESSURE } else { 0.0 };
        Some(Self {
            in_range,
            touch,
            barrel,
            eraser,
            x: f64::from(x).clamp(0.0, 1.0),
            y: f64::from(y).clamp(0.0, 1.0),
            z,
            pressure: tip_pressure,
            altitude,
            azimuth,
        })
    }

    pub(super) fn button_mask(self) -> u32 {
        u32::from(self.touch) | (u32::from(self.barrel) << 1) | (u32::from(self.eraser) << 2)
    }
}

/// Converts screen-space tilt in degrees (`-89..89`) into Apple Pencil polar `(altitude_rad, azimuth_rad)`,
/// matching hosted `DroidVMVirtioInput.c:631-660` (`altitude` from normal, UIKit `altitudeAngle = pi/2 - altitude`;
/// `azimuth` negated for UIKit y-up sense).
pub(super) fn polar_from_tilt_deg(tilt_x_deg: f32, tilt_y_deg: f32) -> (f64, f64) {
    let tx = if tilt_x_deg.is_finite() { f64::from(tilt_x_deg.clamp(-89.0, 89.0)) } else { 0.0 };
    let ty = if tilt_y_deg.is_finite() { f64::from(tilt_y_deg.clamp(-89.0, 89.0)) } else { 0.0 };
    let tan_x = tx.to_radians().tan();
    let tan_y = ty.to_radians().tan();
    let r = tan_x.hypot(tan_y);
    let altitude = r.atan();
    let azimuth = if r == 0.0 { 0.0 } else { -tan_y.atan2(tan_x) };
    (altitude, azimuth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_event_data_matches_ios_27_layout_and_units() {
        let mut data = [0; 80];
        let light = Sample::decode(6, 347.5, 0.0, 0.0).unwrap();
        assert_eq!(light.event_data(0, &mut data), 80);
        assert_eq!(&data[16..24], &[347u32.to_le_bytes(), 347u32.to_le_bytes()].concat());
        assert_eq!(f64::from_le_bytes(data[72..80].try_into().unwrap()), 347.5);

        let near = Sample::decode(7, 1.0, 310.0, 0.0).unwrap();
        assert_eq!(near.event_data(0, &mut data), 24);
        assert_eq!(&data[16..24], &[0x42, 0, 0, 0, 1, 0, 0, 0]);
        let far = Sample::decode(7, 0.0, 42.0, 0.0).unwrap();
        assert_eq!(far.event_data(0, &mut data), 24);
        assert_eq!(&data[16..24], &[0; 8]);

        let pressure = Sample::decode(8, 101_325.0, 0.0, 0.0).unwrap();
        assert_eq!(pressure.event_data(7, &mut data), 24);
        let kpa = f64::from(i32::from_le_bytes(data[16..20].try_into().unwrap())) / 65_536.0;
        assert!((kpa - 101.325).abs() < 0.000_02);
        assert_eq!(&data[20..24], &7u32.to_le_bytes());
    }

    #[test]
    fn rejects_bad_input_without_inventing_a_measurement() {
        assert_eq!(Sample::decode(1, 0.0, 0.0, 0.0), None);
        assert_eq!(Sample::decode(6, f32::NAN, 0.0, 0.0), None);
        assert_eq!(Sample::decode(7, 2.0, 0.0, 0.0), None);
        assert_eq!(Sample::decode(8, 0.0, 0.0, 0.0), None);
    }

    #[test]
    fn stylus_sample_enforces_hover_z_floor_pressure_scale_and_polar_angles() {
        let hover = StylusSample::decode(PEN_FLAG_IN_RANGE | PEN_FLAG_BARREL, 0.4, 0.6, 0.9, 0.0, 30.0, 0.0).unwrap();
        assert!(hover.in_range && !hover.touch && hover.barrel && !hover.eraser);
        assert_eq!(hover.pressure, 0.0);
        assert!((hover.z - PEN_MIN_HOVER_Z).abs() < 1e-9);
        assert!((hover.altitude - 30.0f64.to_radians()).abs() < 1e-6);
        assert_eq!(hover.azimuth, 0.0);
        assert_eq!(hover.button_mask(), 2);

        let stroke = StylusSample::decode(PEN_FLAG_IN_RANGE | PEN_FLAG_TOUCH, 0.5, 0.5, 0.5, 0.3, 0.0, 30.0).unwrap();
        assert!(stroke.in_range && stroke.touch);
        assert_eq!(stroke.z, 0.0);
        assert!((stroke.pressure - 250.0).abs() < 1e-6);
        assert!((stroke.azimuth + core::f64::consts::FRAC_PI_2).abs() < 1e-6);
        assert_eq!(stroke.button_mask(), 1);

        assert!(StylusSample::decode(PEN_FLAG_IN_RANGE, f32::NAN, 0.5, 0.0, 0.5, 0.0, 0.0).is_none());
    }
}
