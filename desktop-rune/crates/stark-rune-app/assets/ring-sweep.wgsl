// Stark running-card ring: a 1pt rounded-rect ring carrying the reference UI's
// 110deg gradient, swept across the card every `period` seconds. Rune isolates
// the ring element and supplies `u_rune.time` because the shader opts into the
// animation clock, so the effect advances in paint without rebuilding the view.
//
// Params (float order, as packed by ShaderUniforms):
//   0 radius (points)
//   1 period (seconds)
//   2..=5 high colour (linear RGBA)
//   6..=9 low colour (linear RGBA)

fn sd_round_box(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_main(in: RuneShaderIn) -> @location(0) vec4<f32> {
    let size = max(u_rune.size, vec2<f32>(1.0));
    let p = in.uv * size - size * 0.5;

    // The gradient is painted inside the 1pt border, matching border_gradient.
    let inset = 0.5;
    let radius = clamp(rune_param(0u), 0.0, min(size.x, size.y) * 0.5);
    let box_half = size * 0.5 - vec2<f32>(inset);
    let d = sd_round_box(p, box_half, max(radius - inset, 0.0));
    let aa = 0.5 / max(u_rune.scale, 1.0);
    let ring = 1.0 - smoothstep(0.5 - aa, 0.5 + aa, abs(d));

    let period = max(rune_param(1u), 0.001);
    let phase = fract(u_rune.time / period);

    // 110deg linear gradient over a 220% background, swept 140% -> -80%.
    let dir = vec2<f32>(cos(radians(110.0)), sin(radians(110.0)));
    let span = max(size.x, size.y);
    let t = (dot(p, dir) / span) * 2.0 + mix(1.4, -0.8, phase);
    let band = smoothstep(0.0, 0.35, t) * (1.0 - smoothstep(0.65, 1.0, t));

    let high = vec4<f32>(
        rune_param(2u), rune_param(3u), rune_param(4u), rune_param(5u)
    );
    let low = vec4<f32>(
        rune_param(6u), rune_param(7u), rune_param(8u), rune_param(9u)
    );
    let colour = mix(low, high, band);
    let alpha = colour.a * ring;
    // Uniform colours are linear `Color`s. Convert only when the target is an
    // sRGB-blended surface; the helper is part of Rune's shader prelude.
    var rgb = colour.rgb;
    if (u_rune.srgb_blend != 0u) {
        rgb = rune_linear_to_srgb(rgb);
    }
    return vec4<f32>(rgb * alpha, alpha);
}
