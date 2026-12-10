//! J2000 ↔ equator-of-date (JNow) conversion.
//!
//! The HTTP API, catalogs, the atlas and the plate solver all work in J2000
//! (ICRF). INDI mounts take and report `EQUATORIAL_EOD_COORD`, which is the
//! equator and equinox of date. In 2026 the two differ by ~0.35° in RA, so every
//! coordinate crossing the mount boundary goes through this module.
//!
//! IAU 1976 precession only. Nutation (≤ 17″) and aberration (≤ 20″) are left
//! out: both are well under the closed-loop GoTo tolerance of 100″.

/// Julian centuries since J2000.0 for the current system time.
pub fn centuries_since_j2000() -> f64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    (unix / 86400.0 + 2440587.5 - 2451545.0) / 36525.0
}

/// IAU 1976 precession angles (ζ, z, θ) in radians.
fn precession_angles(t: f64) -> (f64, f64, f64) {
    let a = (1.0_f64 / 3600.0).to_radians();
    let zeta = (2306.2181 * t + 0.30188 * t * t + 0.017998 * t * t * t) * a;
    let z = (2306.2181 * t + 1.09468 * t * t + 0.018203 * t * t * t) * a;
    let theta = (2004.3109 * t - 0.42665 * t * t - 0.041833 * t * t * t) * a;
    (zeta, z, theta)
}

/// J2000 → equator of date (degrees), at `t` Julian centuries since J2000.
/// Same formulas as the app's `j2000ToDate`.
pub fn j2000_to_eod_at(ra_deg: f64, dec_deg: f64, t: f64) -> (f64, f64) {
    let (zeta, z, theta) = precession_angles(t);
    let (ra, dec) = (ra_deg.to_radians() + zeta, dec_deg.to_radians());
    let a = dec.cos() * ra.sin();
    let b = theta.cos() * dec.cos() * ra.cos() - theta.sin() * dec.sin();
    let c = theta.sin() * dec.cos() * ra.cos() + theta.cos() * dec.sin();
    ((a.atan2(b) + z).to_degrees().rem_euclid(360.0), c.clamp(-1.0, 1.0).asin().to_degrees())
}

/// Equator of date → J2000 (degrees), at `t` Julian centuries since J2000.
pub fn eod_to_j2000_at(ra_deg: f64, dec_deg: f64, t: f64) -> (f64, f64) {
    let (zeta, z, theta) = precession_angles(t);
    let (ra, dec) = (ra_deg.to_radians() - z, dec_deg.to_radians());
    let a = dec.cos() * ra.sin();
    let b = theta.cos() * dec.cos() * ra.cos() + theta.sin() * dec.sin();
    let c = -theta.sin() * dec.cos() * ra.cos() + theta.cos() * dec.sin();
    let ra0 = a.atan2(b) - zeta;
    (ra0.to_degrees().rem_euclid(360.0), c.clamp(-1.0, 1.0).asin().to_degrees())
}

/// J2000 → equator of date now, in degrees.
pub fn j2000_to_eod(ra_deg: f64, dec_deg: f64) -> (f64, f64) {
    j2000_to_eod_at(ra_deg, dec_deg, centuries_since_j2000())
}

/// Equator of date now → J2000, in degrees.
pub fn eod_to_j2000(ra_deg: f64, dec_deg: f64) -> (f64, f64) {
    eod_to_j2000_at(ra_deg, dec_deg, centuries_since_j2000())
}

/// J2000 (RA hours, Dec degrees) → mount EOD (RA hours in [0, 24), Dec degrees).
pub fn j2000_to_mount(ra_h: f64, dec_deg: f64) -> (f64, f64) {
    let (ra, dec) = j2000_to_eod(ra_h * 15.0, dec_deg);
    ((ra / 15.0).rem_euclid(24.0), dec)
}

/// Mount EOD (RA hours, Dec degrees) → J2000 (RA hours in [0, 24), Dec degrees).
pub fn mount_to_j2000(ra_h: f64, dec_deg: f64) -> (f64, f64) {
    let (ra, dec) = eod_to_j2000(ra_h * 15.0, dec_deg);
    ((ra / 15.0).rem_euclid(24.0), dec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap180(deg: f64) -> f64 {
        let w = deg.rem_euclid(360.0);
        if w > 180.0 { w - 360.0 } else { w }
    }

    #[test]
    fn precession_round_trip() {
        for &(ra, dec) in &[(0.0, 0.0), (250.42, 36.46), (37.95, 89.26), (180.0, -60.0), (359.9, 10.0)] {
            let (r1, d1) = j2000_to_eod_at(ra, dec, 0.269);
            let (r2, d2) = eod_to_j2000_at(r1, d1, 0.269);
            let sep = (wrap180(r2 - ra) * dec.to_radians().cos()).hypot(d2 - dec) * 3600.0;
            assert!(sep < 0.01, "round trip off by {sep}″ at ({ra}, {dec})");
        }
    }

    #[test]
    fn precession_magnitude_2026() {
        // Pole of date is ~9′ from the J2000 pole in 2026 (t ≈ 0.269).
        let (_, dec) = eod_to_j2000_at(0.0, 90.0, 0.269);
        let off = (90.0 - dec) * 60.0;
        assert!((off - 9.0).abs() < 0.3, "pole offset {off}′");
    }

    /// Jupiter on 2026-12-07 22:00 UTC, from Stellarium Web: ICRF
    /// (149.1136°, +13.4287°) and JNOW (149.4797°, +13.2999°).
    #[test]
    fn jupiter_2026_12_07_matches_stellarium_jnow() {
        let t = (2461382.416_667 - 2451545.0) / 36525.0;
        let (ra, dec) = j2000_to_eod_at(149.1136, 13.4287, t);
        let sep = (wrap180(ra - 149.4797) * dec.to_radians().cos()).hypot(dec - 13.2999) * 3600.0;
        // Stellarium's JNOW includes nutation and aberration; we don't.
        assert!(sep < 40.0, "JNow off by {sep}″: got ({ra}, {dec})");
    }
}
