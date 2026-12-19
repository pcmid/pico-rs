use super::{et_aadt_grid_coord, forward_et_aadt_mesh_1d, invert_et_aadt_mesh_1d};

#[test]
fn et_aadt_mesh_forward_and_inverse_are_exact_piecewise_inverses() {
    assert_eq!(et_aadt_grid_coord(0), 0.0);
    assert!((et_aadt_grid_coord(1) - 2.0 / 32.0).abs() < 1e-6);
    assert!((et_aadt_grid_coord(29) - 30.0 / 32.0).abs() < 1e-6);
    assert_eq!(et_aadt_grid_coord(30), 1.0);

    for large_tier in [false, true] {
        for gaze in [0.1875_f32, 0.375, 0.5, 0.625, 0.8125] {
            let mut prev_s = -1.0_f32;
            for step in 0..=400 {
                let w = (step as f32) / 400.0;
                let s = invert_et_aadt_mesh_1d(w, gaze, large_tier);
                assert!(
                    s >= prev_s - 1e-6,
                    "inverse curve must be monotonic: w={w}, gaze={gaze}, large={large_tier}"
                );
                prev_s = s;
                let roundtrip_w = forward_et_aadt_mesh_1d(s, gaze, large_tier);
                assert!(
                    (roundtrip_w - w).abs() < 2e-5,
                    "forward(invert(w)) mismatch at w={w}, gaze={gaze}, large={large_tier}: got {roundtrip_w}"
                );
            }
        }
    }

    // Foveal center slope check: 2.0x for standard tier (<3000 -> 1/2 coded), 2.4x for high-res tier (>=3000 -> 5/12 coded)
    let w_std_lo = forward_et_aadt_mesh_1d(0.48, 0.5, false);
    let w_std_hi = forward_et_aadt_mesh_1d(0.52, 0.5, false);
    let slope_std = (w_std_hi - w_std_lo) / 0.04;
    assert!((slope_std - 2.0).abs() < 1e-4, "slope_std={slope_std}");

    let w_hi_lo = forward_et_aadt_mesh_1d(0.48, 0.5, true);
    let w_hi_hi = forward_et_aadt_mesh_1d(0.52, 0.5, true);
    let slope_large = (w_hi_hi - w_hi_lo) / 0.04;
    assert!(
        (slope_large - 2.4).abs() < 1e-4,
        "slope_large={slope_large}"
    );
}
