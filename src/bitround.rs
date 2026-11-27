//! IEEE-754 mantissa bitrounding (identical to `numcodecs.BitRound` / `xbitinfo`).
//!
//! Rounding trailing mantissa bits to zero in-place before standard Blosc+Zstd+BitShuffle
//! compression yields high compression ratios on meteorological float arrays while keeping
//! the stored Zarr array 100% standard (zero external codec dependencies on read).

/// Round `f32` values in-place to `keepbits` significand (mantissa) bits (1..=23).
///
/// Preserves `NaN`, `±Inf`, and `±0.0`. Uses round-to-nearest-even (ties to even),
/// matching `numcodecs.BitRound`.
#[allow(dead_code)]
pub fn bitround_f32_slice(data: &mut [f32], keepbits: u8) {
    if keepbits >= 23 {
        return;
    }
    let drop_bits = 23u32 - u32::from(keepbits);
    let mask = !((1u32 << drop_bits) - 1);
    let half = 1u32 << (drop_bits - 1);
    let lsb_bit = 1u32 << drop_bits;

    for val in data.iter_mut() {
        let bits = val.to_bits();
        let exp = (bits >> 23) & 0xFF;
        // Skip NaN, Inf (exp == 0xFF), and zero/subnormals (exp == 0)
        if exp == 0xFF || exp == 0 {
            continue;
        }
        // Round to nearest, ties to even:
        // Add (half - 1 + lsb), then mask off dropped bits.
        let lsb = (bits & lsb_bit) >> drop_bits;
        let rounded = bits.wrapping_add(half - 1 + lsb) & mask;
        *val = f32::from_bits(rounded);
    }
}

/// Round `f64` values in-place to `keepbits` significand (mantissa) bits (1..=52).
///
/// Preserves `NaN`, `±Inf`, and `±0.0`. Uses round-to-nearest-even.
#[allow(dead_code)]
pub fn bitround_f64_slice(data: &mut [f64], keepbits: u8) {
    if keepbits >= 52 {
        return;
    }
    let drop_bits = 52u32 - u32::from(keepbits);
    let mask = !((1u64 << drop_bits) - 1);
    let half = 1u64 << (drop_bits - 1);
    let lsb_bit = 1u64 << drop_bits;

    for val in data.iter_mut() {
        let bits = val.to_bits();
        let exp = (bits >> 52) & 0x7FF;
        if exp == 0x7FF || exp == 0 {
            continue;
        }
        let lsb = (bits & lsb_bit) >> drop_bits;
        let rounded = bits.wrapping_add(half - 1 + lsb) & mask;
        *val = f64::from_bits(rounded);
    }
}

/// Round raw little-endian float32 bytes in-place.
pub fn bitround_f32_le_bytes(bytes: &mut [u8], keepbits: u8) {
    if keepbits >= 23 || !bytes.len().is_multiple_of(4) {
        return;
    }
    let drop_bits = 23u32 - u32::from(keepbits);
    let mask = !((1u32 << drop_bits) - 1);
    let half = 1u32 << (drop_bits - 1);
    let lsb_bit = 1u32 << drop_bits;

    for chunk in bytes.as_chunks_mut::<4>().0 {
        let bits = u32::from_le_bytes(*chunk);
        let exp = (bits >> 23) & 0xFF;
        if exp == 0xFF || exp == 0 {
            continue;
        }
        let lsb = (bits & lsb_bit) >> drop_bits;
        let rounded = bits.wrapping_add(half - 1 + lsb) & mask;
        *chunk = rounded.to_le_bytes();
    }
}

/// Round raw little-endian float64 bytes in-place.
pub fn bitround_f64_le_bytes(bytes: &mut [u8], keepbits: u8) {
    if keepbits >= 52 || !bytes.len().is_multiple_of(8) {
        return;
    }
    let drop_bits = 52u32 - u32::from(keepbits);
    let mask = !((1u64 << drop_bits) - 1);
    let half = 1u64 << (drop_bits - 1);
    let lsb_bit = 1u64 << drop_bits;

    for chunk in bytes.as_chunks_mut::<8>().0 {
        let bits = u64::from_le_bytes(*chunk);
        let exp = (bits >> 52) & 0x7FF;
        if exp == 0x7FF || exp == 0 {
            continue;
        }
        let lsb = (bits & lsb_bit) >> drop_bits;
        let rounded = bits.wrapping_add(half - 1 + lsb) & mask;
        *chunk = rounded.to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_special_values_f32() {
        let mut vals = vec![
            0.0f32,
            -0.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1.0,
            -1.0,
        ];
        bitround_f32_slice(&mut vals, 10);
        assert_eq!(vals[0].to_bits(), 0.0f32.to_bits());
        assert_eq!(vals[1].to_bits(), (-0.0f32).to_bits());
        assert!(vals[2].is_nan());
        assert!(vals[3].is_infinite() && vals[3].is_sign_positive());
        assert!(vals[4].is_infinite() && vals[4].is_sign_negative());
        assert_eq!(vals[5], 1.0);
        assert_eq!(vals[6], -1.0);
    }

    #[test]
    fn bounded_relative_error_f32() {
        let orig: Vec<f32> = (1..=10_000)
            .map(|i| (i as f32) * 0.0371 - 123.456)
            .collect();
        for keepbits in [8u8, 12, 16] {
            let mut rounded = orig.clone();
            bitround_f32_slice(&mut rounded, keepbits);
            let bound = 0.5 * 2.0f32.powi(-(keepbits as i32));
            let drop_mask = (1u32 << (23 - keepbits)) - 1;
            for (&a, &b) in orig.iter().zip(rounded.iter()) {
                assert_eq!(b.to_bits() & drop_mask, 0);
                if a.abs() > 1e-6 {
                    let rel = (a - b).abs() / a.abs();
                    assert!(
                        rel <= bound * 1.01,
                        "rel={rel} > bound={bound} for a={a} b={b}"
                    );
                }
            }
        }
    }

    #[test]
    fn le_bytes_matches_slice_f32() {
        let orig = vec![273.15f32, -40.12345, 101325.67, f32::NAN, 0.0];
        let mut slice_out = orig.clone();
        bitround_f32_slice(&mut slice_out, 12);

        let mut raw: Vec<u8> = orig.iter().flat_map(|v| v.to_le_bytes()).collect();
        bitround_f32_le_bytes(&mut raw, 12);
        let bytes_out: Vec<f32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();

        for (a, b) in slice_out.iter().zip(bytes_out.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn bounded_relative_error_f64() {
        let orig: Vec<f64> = (1..=5_000)
            .map(|i| (i as f64) * 0.123456789 - 42.5)
            .collect();
        let mut raw: Vec<u8> = orig.iter().flat_map(|v| v.to_le_bytes()).collect();
        bitround_f64_le_bytes(&mut raw, 16);
        let bound = 0.5 * 2.0f64.powi(-16);
        for (i, c) in raw.as_chunks::<8>().0.iter().enumerate() {
            let b = f64::from_le_bytes(*c);
            let a = orig[i];
            if a.abs() > 1e-9 {
                let rel = (a - b).abs() / a.abs();
                assert!(rel <= bound * 1.01, "rel={rel} > bound={bound}");
            }
        }
    }
}
