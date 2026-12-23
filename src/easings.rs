use std::f64::consts::PI;

pub type EasingFn = fn(f64) -> f64;

/// Complete list of all 42 TaskbarX easing styles plus "none" and editable "custom".
pub const ALL_EASINGS: &[(&str, &str)] = &[
    ("custom", "Custom Curve"),
    ("none", "Instant (None)"),
    ("linear", "Linear"),
    ("cubiceaseinout", "Cubic Ease In-Out"),
    ("cubiceaseout", "Cubic Ease Out"),
    ("cubiceasein", "Cubic Ease In"),
    ("cubiceaseoutin", "Cubic Ease Out-In"),
    ("expoeaseout", "Expo Ease Out"),
    ("expoeasein", "Expo Ease In"),
    ("expoeaseinout", "Expo Ease In-Out"),
    ("expoeaseoutin", "Expo Ease Out-In"),
    ("backeaseout", "Back Ease Out"),
    ("backeasein", "Back Ease In"),
    ("backeaseinout", "Back Ease In-Out"),
    ("backeaseoutin", "Back Ease Out-In"),
    ("circeaseout", "Circ Ease Out"),
    ("circeasein", "Circ Ease In"),
    ("circeaseinout", "Circ Ease In-Out"),
    ("circeaseoutin", "Circ Ease Out-In"),
    ("quadeaseout", "Quad Ease Out"),
    ("quadeasein", "Quad Ease In"),
    ("quadeaseinout", "Quad Ease In-Out"),
    ("quadeaseoutin", "Quad Ease Out-In"),
    ("sineeaseout", "Sine Ease Out"),
    ("sineeasein", "Sine Ease In"),
    ("sineeaseinout", "Sine Ease In-Out"),
    ("sineeaseoutin", "Sine Ease Out-In"),
    ("quarteaseout", "Quart Ease Out"),
    ("quarteasein", "Quart Ease In"),
    ("quarteaseinout", "Quart Ease In-Out"),
    ("quarteaseoutin", "Quart Ease Out-In"),
    ("quinteaseout", "Quint Ease Out"),
    ("quinteasein", "Quint Ease In"),
    ("quinteaseinout", "Quint Ease In-Out"),
    ("quinteaseoutin", "Quint Ease Out-In"),
    ("elasticeaseout", "Elastic Ease Out"),
    ("elasticeasein", "Elastic Ease In"),
    ("elasticeaseinout", "Elastic Ease In-Out"),
    ("elasticeaseoutin", "Elastic Ease Out-In"),
    ("bounceeaseout", "Bounce Ease Out"),
    ("bounceeasein", "Bounce Ease In"),
    ("bounceeaseinout", "Bounce Ease In-Out"),
    ("bounceeaseoutin", "Bounce Ease Out-In"),
];

/// Evaluates either a named built-in easing or the user-defined `"custom"` spline curve.
/// Returns `None` for `"none"` (instant jump).
pub fn eval_named(name: &str, t: f64, custom_pts: &[[f64; 2]]) -> Option<f64> {
    if name.eq_ignore_ascii_case("none") {
        return None;
    }
    if name.eq_ignore_ascii_case("custom") {
        return Some(eval_custom(t, custom_pts));
    }
    resolve(name).map(|f| f(t))
}

/// Smooth Catmull-Rom / cubic Hermite interpolation through `(0,0) -> pts... -> (1,1)`.
pub fn eval_custom(t: f64, pts: &[[f64; 2]]) -> f64 {
    let x = clamp01(t);
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    if pts.is_empty() {
        return x;
    }
    let mut knots: Vec<[f64; 2]> = Vec::with_capacity(pts.len() + 2);
    knots.push([0.0, 0.0]);
    for &p in pts {
        if p[0].is_finite() && p[1].is_finite() && p[0] > 0.005 && p[0] < 0.995 {
            knots.push([p[0], p[1].clamp(-0.35, 1.35)]);
        }
    }
    knots.sort_by(|a, b| a[0].total_cmp(&b[0]));
    knots.push([1.0, 1.0]);

    let n = knots.len();
    let mut seg = 0usize;
    while seg + 2 < n && x > knots[seg + 1][0] {
        seg += 1;
    }
    let p0 = knots[seg];
    let p1 = knots[seg + 1];
    let dx = (p1[0] - p0[0]).max(1e-6);
    let u = ((x - p0[0]) / dx).clamp(0.0, 1.0);

    // Fritsch-Carlson / Catmull-Rom tangent estimation per knot.
    let tangent = |idx: usize| -> f64 {
        if idx == 0 {
            let d = (knots[1][0] - knots[0][0]).max(1e-6);
            (knots[1][1] - knots[0][1]) / d
        } else if idx + 1 >= n {
            let d = (knots[n - 1][0] - knots[n - 2][0]).max(1e-6);
            (knots[n - 1][1] - knots[n - 2][1]) / d
        } else {
            let d = (knots[idx + 1][0] - knots[idx - 1][0]).max(1e-6);
            (knots[idx + 1][1] - knots[idx - 1][1]) / d
        }
    };
    let m0 = tangent(seg) * dx;
    let m1 = tangent(seg + 1) * dx;
    let u2 = u * u;
    let u3 = u2 * u;
    let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
    let h10 = u3 - 2.0 * u2 + u;
    let h01 = -2.0 * u3 + 3.0 * u2;
    let h11 = u3 - u2;
    (h00 * p0[1] + h10 * m0 + h01 * p1[1] + h11 * m1).clamp(-0.5, 1.5)
}

pub fn resolve(name: &str) -> Option<EasingFn> {
    match name.to_ascii_lowercase().as_str() {
        "none" => None,
        "linear" => Some(linear),
        "quadeasein" => Some(quad_in),
        "quadeaseout" => Some(quad_out),
        "quadeaseinout" => Some(quad_in_out),
        "quadeaseoutin" => Some(quad_out_in),
        "cubiceasein" => Some(cubic_in),
        "cubiceaseout" => Some(cubic_out),
        "cubiceaseinout" => Some(cubic_in_out),
        "cubiceaseoutin" => Some(cubic_out_in),
        "quarteasein" => Some(quart_in),
        "quarteaseout" => Some(quart_out),
        "quarteaseinout" => Some(quart_in_out),
        "quarteaseoutin" => Some(quart_out_in),
        "quinteasein" => Some(quint_in),
        "quinteaseout" => Some(quint_out),
        "quinteaseinout" => Some(quint_in_out),
        "quinteaseoutin" => Some(quint_out_in),
        "sineeasein" => Some(sine_in),
        "sineeaseout" => Some(sine_out),
        "sineeaseinout" => Some(sine_in_out),
        "sineeaseoutin" => Some(sine_out_in),
        "expoeasein" => Some(expo_in),
        "expoeaseout" => Some(expo_out),
        "expoeaseinout" => Some(expo_in_out),
        "expoeaseoutin" => Some(expo_out_in),
        "circeasein" => Some(circ_in),
        "circeaseout" => Some(circ_out),
        "circeaseinout" => Some(circ_in_out),
        "circeaseoutin" => Some(circ_out_in),
        "backeasein" => Some(back_in),
        "backeaseout" => Some(back_out),
        "backeaseinout" => Some(back_in_out),
        "backeaseoutin" => Some(back_out_in),
        "elasticeasein" => Some(elastic_in),
        "elasticeaseout" => Some(elastic_out),
        "elasticeaseinout" => Some(elastic_in_out),
        "elasticeaseoutin" => Some(elastic_out_in),
        "bounceeasein" => Some(bounce_in),
        "bounceeaseout" => Some(bounce_out),
        "bounceeaseinout" => Some(bounce_in_out),
        "bounceeaseoutin" => Some(bounce_out_in),
        _ => Some(cubic_in_out),
    }
}

#[inline]
fn clamp01(t: f64) -> f64 {
    t.clamp(0.0, 1.0)
}

#[inline]
fn out_in(t: f64, ease_out: fn(f64) -> f64, ease_in: fn(f64) -> f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 {
        0.5 * ease_out(t * 2.0)
    } else {
        0.5 + 0.5 * ease_in((t - 0.5) * 2.0)
    }
}

fn linear(t: f64) -> f64 {
    clamp01(t)
}

fn quad_in(t: f64) -> f64 {
    let t = clamp01(t);
    t * t
}
fn quad_out(t: f64) -> f64 {
    let t = clamp01(t);
    1.0 - (1.0 - t) * (1.0 - t)
}
fn quad_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 { 2.0 * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(2) / 2.0 }
}
fn quad_out_in(t: f64) -> f64 {
    out_in(t, quad_out, quad_in)
}

fn cubic_in(t: f64) -> f64 {
    let t = clamp01(t);
    t * t * t
}
fn cubic_out(t: f64) -> f64 {
    let t = clamp01(t);
    1.0 - (1.0 - t).powi(3)
}
fn cubic_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}
fn cubic_out_in(t: f64) -> f64 {
    out_in(t, cubic_out, cubic_in)
}

fn quart_in(t: f64) -> f64 {
    clamp01(t).powi(4)
}
fn quart_out(t: f64) -> f64 {
    1.0 - (1.0 - clamp01(t)).powi(4)
}
fn quart_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 { 8.0 * t.powi(4) } else { 1.0 - (-2.0 * t + 2.0).powi(4) / 2.0 }
}
fn quart_out_in(t: f64) -> f64 {
    out_in(t, quart_out, quart_in)
}

fn quint_in(t: f64) -> f64 {
    clamp01(t).powi(5)
}
fn quint_out(t: f64) -> f64 {
    1.0 - (1.0 - clamp01(t)).powi(5)
}
fn quint_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 { 16.0 * t.powi(5) } else { 1.0 - (-2.0 * t + 2.0).powi(5) / 2.0 }
}
fn quint_out_in(t: f64) -> f64 {
    out_in(t, quint_out, quint_in)
}

fn sine_in(t: f64) -> f64 {
    1.0 - ((clamp01(t) * PI) / 2.0).cos()
}
fn sine_out(t: f64) -> f64 {
    ((clamp01(t) * PI) / 2.0).sin()
}
fn sine_in_out(t: f64) -> f64 {
    -(((PI * clamp01(t)).cos()) - 1.0) / 2.0
}
fn sine_out_in(t: f64) -> f64 {
    out_in(t, sine_out, sine_in)
}

fn expo_in(t: f64) -> f64 {
    let t = clamp01(t);
    if t <= 0.0 { 0.0 } else { 2.0_f64.powf(10.0 * t - 10.0) }
}
fn expo_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t >= 1.0 { 1.0 } else { 1.0 - 2.0_f64.powf(-10.0 * t) }
}
fn expo_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else if t < 0.5 {
        2.0_f64.powf(20.0 * t - 10.0) / 2.0
    } else {
        (2.0 - 2.0_f64.powf(-20.0 * t + 10.0)) / 2.0
    }
}
fn expo_out_in(t: f64) -> f64 {
    out_in(t, expo_out, expo_in)
}

fn circ_in(t: f64) -> f64 {
    let t = clamp01(t);
    1.0 - (1.0 - t * t).max(0.0).sqrt()
}
fn circ_out(t: f64) -> f64 {
    let t = clamp01(t);
    (1.0 - (t - 1.0).powi(2)).max(0.0).sqrt()
}
fn circ_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 {
        (1.0 - (1.0 - (2.0 * t).powi(2)).max(0.0).sqrt()) / 2.0
    } else {
        ((1.0 - (-2.0 * t + 2.0).powi(2)).max(0.0).sqrt() + 1.0) / 2.0
    }
}
fn circ_out_in(t: f64) -> f64 {
    out_in(t, circ_out, circ_in)
}

const BACK_S: f64 = 1.70158;
const BACK_S2: f64 = BACK_S * 1.525;

fn back_in(t: f64) -> f64 {
    let t = clamp01(t);
    (BACK_S + 1.0) * t * t * t - BACK_S * t * t
}
fn back_out(t: f64) -> f64 {
    let t = clamp01(t);
    1.0 + (BACK_S + 1.0) * (t - 1.0).powi(3) + BACK_S * (t - 1.0).powi(2)
}
fn back_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 {
        ((2.0 * t).powi(2) * ((BACK_S2 + 1.0) * 2.0 * t - BACK_S2)) / 2.0
    } else {
        ((2.0 * t - 2.0).powi(2) * ((BACK_S2 + 1.0) * (t * 2.0 - 2.0) + BACK_S2) + 2.0) / 2.0
    }
}
fn back_out_in(t: f64) -> f64 {
    out_in(t, back_out, back_in)
}

fn elastic_in(t: f64) -> f64 {
    let t = clamp01(t);
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else {
        let c4 = (2.0 * PI) / 3.0;
        -(2.0_f64.powf(10.0 * t - 10.0)) * ((t * 10.0 - 10.75) * c4).sin()
    }
}
fn elastic_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else {
        let c4 = (2.0 * PI) / 3.0;
        2.0_f64.powf(-10.0 * t) * ((t * 10.0 - 0.75) * c4).sin() + 1.0
    }
}
fn elastic_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else {
        let c5 = (2.0 * PI) / 4.5;
        if t < 0.5 {
            -(2.0_f64.powf(20.0 * t - 10.0) * ((20.0 * t - 11.125) * c5).sin()) / 2.0
        } else {
            (2.0_f64.powf(-20.0 * t + 10.0) * ((20.0 * t - 11.125) * c5).sin()) / 2.0 + 1.0
        }
    }
}
fn elastic_out_in(t: f64) -> f64 {
    out_in(t, elastic_out, elastic_in)
}

fn bounce_out(t: f64) -> f64 {
    let mut t = clamp01(t);
    const N1: f64 = 7.5625;
    const D1: f64 = 2.75;
    if t < 1.0 / D1 {
        N1 * t * t
    } else if t < 2.0 / D1 {
        t -= 1.5 / D1;
        N1 * t * t + 0.75
    } else if t < 2.5 / D1 {
        t -= 2.25 / D1;
        N1 * t * t + 0.9375
    } else {
        t -= 2.625 / D1;
        N1 * t * t + 0.984375
    }
}
fn bounce_in(t: f64) -> f64 {
    1.0 - bounce_out(1.0 - clamp01(t))
}
fn bounce_in_out(t: f64) -> f64 {
    let t = clamp01(t);
    if t < 0.5 {
        (1.0 - bounce_out(1.0 - 2.0 * t)) / 2.0
    } else {
        (1.0 + bounce_out(2.0 * t - 1.0)) / 2.0
    }
}
fn bounce_out_in(t: f64) -> f64 {
    out_in(t, bounce_out, bounce_in)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_easings_endpoints_and_finite() {
        assert_eq!(ALL_EASINGS.len(), 43);
        let custom_pts = [[0.25, 0.1], [0.75, 0.9]];
        for &(id, _) in ALL_EASINGS {
            if id == "none" {
                assert!(eval_named(id, 0.5, &custom_pts).is_none());
                continue;
            }
            let v0 = eval_named(id, 0.0, &custom_pts).expect("easing must evaluate");
            let v1 = eval_named(id, 1.0, &custom_pts).expect("easing must evaluate");
            assert!(v0.is_finite() && (v0 - 0.0).abs() < 1e-4, "{id}(0) = {v0}");
            assert!(v1.is_finite() && (v1 - 1.0).abs() < 1e-4, "{id}(1) = {v1}");
            for step in 1..10 {
                let v = eval_named(id, step as f64 / 10.0, &custom_pts).unwrap();
                assert!(v.is_finite(), "{id} non-finite at step {step}");
            }
        }
    }

    #[test]
    fn custom_curve_interpolates_control_points() {
        assert!((eval_custom(0.5, &[]) - 0.5).abs() < 1e-6);
        let pts = [[0.5, 0.85]];
        let mid = eval_custom(0.5, &pts);
        assert!((mid - 0.85).abs() < 1e-6, "mid={mid}");
        assert!((eval_custom(0.0, &pts) - 0.0).abs() < 1e-6);
        assert!((eval_custom(1.0, &pts) - 1.0).abs() < 1e-6);
    }
}
