// SPDX-License-Identifier: GPL-3.0-only
// Shaders del compositor: port a HLSL (Shader Model 5) de los shaders Metal de
// Midulive (src/engine/compositor.rs). Cada capa es un quad que se dibuja en el
// destino: en un NV12, una vez en el plano Y y otra en el CbCr; en un BGRA, una.

cbuffer Uniforms : register(b0) {
    float4 rect;   // esquinas en clip space: x0, y0 (arriba-izq), x1, y1 (abajo-der)
    float4 color;  // color sólido (modo 0)
    float4 decode; // y_offset, y_scale, c_scale, opacidad
    float4 region; // parte visible de la textura (recorte): u0, v0, u1, v1
    int4 modes;    // origen (0 color, 1 BGRA, 2 NV12), color origen (bit0 = BT.709, bit1 = Display P3),
                   // plano destino (1 = Y, 2 = CbCr, 3 = RGB), flags destino (bit0 = 709, bit1 = rango vídeo)
    float4 shape;  // forma en px de destino: ancho, alto, radio de las esquinas, grosor del borde
    float4 quad;   // quad en px de destino: ancho, alto; sombra: desenfoque (px), opacidad
    float4 border; // color del borde (rgb)
    int4 fx;       // x: recortar a la forma, y: máscara de persona (textura 2), z: capa de sombra; w: hay recorte de UV
};

cbuffer Params : register(b1) {
    float4 params; // reducción por bloques: n, ancho y alto de salida
};

Texture2D<float4> tex0 : register(t0);
Texture2D<float4> tex1 : register(t1);
Texture2D<float4> person : register(t2);
SamplerState smp : register(s0);

struct VertexOut {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float2 local : TEXCOORD1; // 0..1 dentro del quad
};

static const float2 UNIT[6] = {
    float2(0, 0), float2(1, 0), float2(0, 1),
    float2(1, 0), float2(1, 1), float2(0, 1),
};

VertexOut layer_vs(uint vid : SV_VertexID) {
    float2 p = UNIT[vid];
    VertexOut o;
    o.position = float4(lerp(rect.x, rect.z, p.x), lerp(rect.y, rect.w, p.y), 0.0, 1.0);
    o.uv = lerp(region.xy, region.zw, p);
    o.local = p;
    return o;
}

float2 size_of(Texture2D<float4> t) {
    uint w, h;
    t.GetDimensions(w, h);
    return float2(w, h);
}

// Mantiene la muestra dentro del recorte: el filtrado lineal no debe mezclar
// el texel vecino que queda fuera (aparecería como una línea en el borde).
float2 inside(float2 uv, float2 size) {
    if (fx.w == 0) return uv; // El sampler en modo clamp ya limita la textura completa.
    float2 half_texel = 0.5 / size;
    float2 mid = (region.xy + region.zw) * 0.5;
    float2 lo = min(region.xy + half_texel, mid);
    float2 hi = max(region.zw - half_texel, mid);
    return clamp(uv, lo, hi);
}

// Muestreo nítido para reducciones >1,25×: filtro Lanczos-2 separable de 4×4
// taps en espacio de píxel de destino. Sólo filtra bien hasta 2×: lo que se
// reduce más llega ya reducido por `box_ps` (ver `reduce_strong_downscales`).
static const float OFF[4] = { -1.25, -0.4167, 0.4167, 1.25 };
static const float WEIGHT[4] = { -0.0704, 0.5704, 0.5704, -0.0704 };

float4 sample_filtered(Texture2D<float4> t, float2 uv) {
    float2 size = size_of(t);
    float2 dst_step = (region.zw - region.xy) / max(quad.xy, float2(1.0, 1.0));
    float2 scale = dst_step * size;
    if (max(scale.x, scale.y) <= 1.25) {
        return t.SampleLevel(smp, inside(uv, size), 0);
    }
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    [unroll] for (int j = 0; j < 4; j++) {
        float4 row = float4(0.0, 0.0, 0.0, 0.0);
        [unroll] for (int i = 0; i < 4; i++) {
            float2 p = inside(uv + float2(OFF[i], OFF[j]) * dst_step, size);
            row += t.SampleLevel(smp, p, 0) * WEIGHT[i];
        }
        sum += row * WEIGHT[j];
    }
    return sum;
}

float4 sample_bgra(float2 uv) {
    float4 sum = saturate(sample_filtered(tex0, uv));
    sum.rgb = min(sum.rgb, sum.aaa);
    return sum;
}

float sample_luma(float2 uv) {
    return saturate(sample_filtered(tex0, uv).r);
}

// Distancia con signo (en px) al rectángulo redondeado centrado: negativa dentro.
float rounded_box(float2 p, float2 half_size, float r) {
    r = clamp(r, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// Máscara de la persona con contraste: lo dudoso desaparece y el borde se
// afila sin perder el antialias.
float matte(float2 uv) {
    return smoothstep(0.3, 0.7, person.SampleLevel(smp, uv, 0).r);
}

float3 srgb_to_linear(float3 c) {
    return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4);
}

float3 linear_to_srgb(float3 c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

// Convierte primarios Display P3 (D65) a sRGB / Rec. 709 en luz lineal.
float3 p3_to_srgb(float3 c) {
    float3 lin = srgb_to_linear(saturate(c));
    float3 o = float3(
         1.2249401 * lin.r - 0.2249401 * lin.g,
        -0.0420569 * lin.r + 1.0420569 * lin.g,
        -0.0196376 * lin.r - 0.0786361 * lin.g + 1.0982737 * lin.b
    );
    return linear_to_srgb(o);
}

float4 to_target(float3 rgb, float alpha) {
    if (modes.z == 3) {
        return float4(rgb, alpha);
    }
    bool bt709 = (modes.w & 1) != 0;
    bool video_range = (modes.w & 2) != 0;
    float3 k = bt709 ? float3(0.2126, 0.7152, 0.0722) : float3(0.299, 0.587, 0.114);
    float luma = dot(k, rgb); // premultiplicada
    if (modes.z == 1) {
        float value = video_range ? (16.0 / 255.0) * alpha + luma * (219.0 / 255.0) : luma;
        return float4(value, 0.0, 0.0, alpha);
    }
    float cb = (rgb.b - luma) / (bt709 ? 1.8556 : 1.772);
    float cr = (rgb.r - luma) / (bt709 ? 1.5748 : 1.402);
    float scale = video_range ? 224.0 / 255.0 : 1.0;
    float center = video_range ? 128.0 / 255.0 : 0.5;
    return float4(center * alpha + cb * scale, center * alpha + cr * scale, 0.0, alpha);
}

float4 layer_ps(VertexOut i) : SV_Target {
    float opacity = decode.w;

    // Sombra: negro con la forma (o la silueta de la persona) desenfocada.
    if (fx.z == 1) {
        float a;
        if (fx.y == 1) {
            float2 step = quad.z / max(quad.xy, float2(1.0, 1.0)) * (region.zw - region.xy);
            float sum = 0.0;
            [unroll] for (int x = -1; x <= 1; x++) {
                [unroll] for (int y = -1; y <= 1; y++) {
                    sum += matte(i.uv + float2(x, y) * step);
                }
            }
            a = sum / 9.0;
        } else {
            float2 p = (i.local - 0.5) * quad.xy;
            float d = rounded_box(p, shape.xy * 0.5, shape.z);
            float blur = max(quad.z, 0.5);
            a = 1.0 - smoothstep(-blur, blur, d);
        }
        a *= quad.w * opacity;
        return to_target(float3(0.0, 0.0, 0.0), a);
    }

    // Color premultiplicado de la capa.
    float3 rgb;
    float alpha;
    if (modes.x == 0) {
        rgb = color.rgb * opacity;
        alpha = opacity;
    } else if (modes.x == 1) {
        float4 c = sample_bgra(i.uv); // ya premultiplicado
        if ((modes.y & 2) != 0 && c.a > 0.0001) {
            c.rgb = p3_to_srgb(c.rgb / c.a) * c.a;
        }
        rgb = c.rgb * opacity;
        alpha = c.a * opacity;
    } else {
        float y = (sample_luma(i.uv) - decode.x) * decode.y;
        float c_center = (decode.x > 0.0) ? (128.0 / 255.0) : 0.5;
        // El croma (a media resolución) con el mismo filtro: con su propio
        // tamaño, su reducción es la mitad que la de la luma.
        float2 c = (saturate(sample_filtered(tex1, i.uv).rg) - c_center) * decode.z;
        float3 v;
        if ((modes.y & 1) != 0) {
            v = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
        } else {
            v = float3(y + 1.402 * c.y, y - 0.3441 * c.x - 0.7141 * c.y, y + 1.772 * c.x);
        }
        if ((modes.y & 2) != 0) {
            v = p3_to_srgb(v);
        }
        rgb = saturate(v) * opacity;
        alpha = opacity;
    }

    // Quitar el fondo: la máscara deja sólo a la persona.
    if (fx.y == 1) {
        float m = matte(i.uv);
        rgb *= m;
        alpha *= m;
    }

    // Máscara redondeada o circular y borde (antialias de 1 px).
    if (fx.x == 1) {
        float2 p = (i.local - 0.5) * quad.xy;
        float d = rounded_box(p, shape.xy * 0.5, shape.z);
        float outer = saturate(0.5 - d);
        float bw = shape.w;
        if (bw > 0.0) {
            float inner = saturate(0.5 - (d + bw));
            float ring = outer - inner;
            rgb = rgb * inner + border.rgb * ring * opacity;
            alpha = alpha * inner + ring * opacity;
        } else {
            rgb *= outer;
            alpha *= outer;
        }
    }
    return to_target(rgb, alpha);
}

// Reducción previa por bloques: cada texel de salida es la media de un bloque
// de n×n texels de origen (n potencia de 2), con muestras bilineales en la
// esquina de cada 2×2. Triángulo que cubre todo el destino.
float4 box_vs(uint vid : SV_VertexID) : SV_Position {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * 2.0 - 1.0, 0.0, 1.0);
}

float4 box_ps(float4 position : SV_Position) : SV_Target {
    float2 out_size = params.yz;
    float2 block = 1.0 / out_size;
    float2 origin = floor(position.xy) * block;
    int m = max(int(params.x) / 2, 1);
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    [loop] for (int j = 0; j < m; j++) {
        [loop] for (int i = 0; i < m; i++) {
            sum += tex0.SampleLevel(smp, origin + (float2(i, j) + 0.5) / float(m) * block, 0);
        }
    }
    return sum / float(m * m);
}
