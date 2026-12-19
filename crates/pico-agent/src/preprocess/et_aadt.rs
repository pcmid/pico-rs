/// 头显 `31x31` 展开网格单轴第 `idx`（`0..=30`）个顶点的归一化屏幕位置。
pub fn et_aadt_grid_coord(idx: usize) -> f32 {
    if idx == 0 {
        0.0
    } else if idx >= 30 {
        1.0
    } else {
        ((idx + 1) as f32) * (1.0 / 32.0)
    }
}

fn et_aadt_vertex_uv(idx: usize, gaze: f32, large_tier: bool) -> f32 {
    let s = et_aadt_grid_coord(idx);
    let u = if s < 0.25 {
        2.0 * s * s
    } else if s > 0.75 {
        let d = 1.0 - s;
        1.0 - 2.0 * d * d
    } else {
        0.125 + 1.5 * (s - 0.25)
    };
    let g = gaze.clamp(0.1875, 0.8125);
    let lo_edge = g - 0.1875;
    let hi_edge = g + 0.1875;
    if large_tier {
        if u < lo_edge {
            0.64 * u
        } else if u < hi_edge {
            0.64 * lo_edge + 1.6 * (u - lo_edge)
        } else {
            0.64 * lo_edge + 0.6 + 0.64 * (u - hi_edge)
        }
    } else if u < lo_edge {
        0.8 * u
    } else if u < hi_edge {
        0.8 * lo_edge + (4.0 / 3.0) * (u - lo_edge)
    } else {
        0.8 * lo_edge + 0.5 + 0.8 * (u - hi_edge)
    }
}

/// 头显 `31x31` 分段线性网格正向展开函数：`screen_s in [0, 1] -> coded_uv in [0, 1]`。
pub fn forward_et_aadt_mesh_1d(screen_s: f32, gaze: f32, large_tier: bool) -> f32 {
    let s = screen_s.clamp(0.0, 1.0);
    if s <= 0.0 {
        return 0.0;
    }
    if s >= 1.0 {
        return 1.0;
    }
    for hi in 1..=30 {
        let s_lo = et_aadt_grid_coord(hi - 1);
        let s_hi = et_aadt_grid_coord(hi);
        if s <= s_hi || hi == 30 {
            let w_lo = et_aadt_vertex_uv(hi - 1, gaze, large_tier);
            let w_hi = et_aadt_vertex_uv(hi, gaze, large_tier);
            let t = (s - s_lo) / (s_hi - s_lo).max(1e-6);
            return (w_lo + t * (w_hi - w_lo)).clamp(0.0, 1.0);
        }
    }
    1.0
}

fn invert_et_aadt_gaze_curve(w: f32, gaze: f32, large_tier: bool) -> f32 {
    let g = gaze.clamp(0.1875, 0.8125);
    let lo_edge = g - 0.1875;
    let hi_edge = g + 0.1875;
    if large_tier {
        let w_lo = 0.64 * lo_edge;
        let w_hi = w_lo + 0.6;
        if w < w_lo {
            w / 0.64
        } else if w < w_hi {
            lo_edge + (w - w_lo) / 1.6
        } else {
            hi_edge + (w - w_hi) / 0.64
        }
    } else {
        let w_lo = 0.8 * lo_edge;
        let w_hi = w_lo + 0.5;
        if w < w_lo {
            w * 1.25
        } else if w < w_hi {
            lo_edge + (w - w_lo) * 0.75
        } else {
            hi_edge + (w - w_hi) * 1.25
        }
    }
}

fn invert_et_aadt_base_curve(u: f32) -> f32 {
    let uc = u.clamp(0.0, 1.0);
    if uc < 0.125 {
        (0.5 * uc).sqrt()
    } else if uc > 0.875 {
        1.0 - (0.5 * (1.0 - uc)).sqrt()
    } else {
        0.25 + (uc - 0.125) * (2.0 / 3.0)
    }
}

/// PC 侧 ET-AADT 网格预压缩无循环闭式解析反函数（与 `frame_preprocess.comp` 完全一致）：
/// `coded_uv in [0, 1] -> screen_s in [0, 1]`。
pub fn invert_et_aadt_mesh_1d(coded_norm: f32, gaze: f32, large_tier: bool) -> f32 {
    let w = coded_norm.clamp(0.0, 1.0);
    if w <= 0.0 {
        return 0.0;
    }
    if w >= 1.0 {
        return 1.0;
    }
    let u_cont = invert_et_aadt_gaze_curve(w, gaze, large_tier);
    let s_cont = invert_et_aadt_base_curve(u_cont);
    let mut lo = if s_cont < 0.0625 {
        0usize
    } else if s_cont >= 0.9375 {
        29usize
    } else {
        ((s_cont * 32.0).floor() as isize - 1).clamp(1, 28) as usize
    };
    let mut w_lo = et_aadt_vertex_uv(lo, gaze, large_tier);
    let mut w_hi = et_aadt_vertex_uv(lo + 1, gaze, large_tier);
    if w < w_lo && lo > 0 {
        lo -= 1;
        w_hi = w_lo;
        w_lo = et_aadt_vertex_uv(lo, gaze, large_tier);
    } else if w > w_hi && lo < 29 {
        lo += 1;
        w_lo = w_hi;
        w_hi = et_aadt_vertex_uv(lo + 1, gaze, large_tier);
    }
    let s_lo = et_aadt_grid_coord(lo);
    let s_hi = et_aadt_grid_coord(lo + 1);
    let frac = (w - w_lo) / (w_hi - w_lo).max(1e-6);
    (s_lo + frac * (s_hi - s_lo)).clamp(0.0, 1.0)
}
