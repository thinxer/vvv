// WindowServer supplies extended BT.2020 with the sRGB transfer curve.
// A white patch at 2x SDR is 1.3535 in the half-float surface.
vec3 edr_linear(vec3 encoded) {
    vec3 c = max(encoded, 0.0);
    vec3 linear = mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), greaterThan(c, vec3(0.04045)));
    return min(linear, 10.0); // 1,000 nit peak / 100 nit desktop white, as in color.rs
}

// Match vvv_bridge_proto::hdr::sdr_bgr for bitmap and SDR video output.
vec3 edr_to_srgb(vec3 linear) {
    float peak = max(max(linear.r, linear.g), linear.b);
    if (peak > 0.75)
        linear *= (1.0 - 0.0625 / (peak - 0.5)) / peak;
    vec3 c = clamp(mat3( 1.660491, -0.124550, -0.018151,
                       -0.587641,  1.132900, -0.100579,
                       -0.072850, -0.008350,  1.118730) * linear, 0.0, 1.0);
    return mix(c * 12.92, 1.055 * pow(c, vec3(1.0/2.4)) - 0.055, greaterThan(c, vec3(0.0031308)));
}
