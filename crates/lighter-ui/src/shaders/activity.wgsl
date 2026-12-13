// A low-contrast screen of dots, stationary within each file. A travelling
// change in opacity keeps work visible without suggesting a percentage.
fn activity_coverage(local: vec2<f32>, size: vec2<f32>, scale: f32, phase: f32) -> f32 {
    let gap = abs(dot(local / size, vec2<f32>(0.72, 0.28)) - phase);
    let d = min(gap, 1.0 - gap) / 0.255;
    let band = max(0.0, 1.0 - d * d);
    let point = fract(local / (5.0 * scale)) - vec2<f32>(0.5);
    let dots = clamp((0.093 - dot(point, point)) * 14.0, 0.0, 1.0);
    return band * band * (0.035 + 0.29 * dots);
}
