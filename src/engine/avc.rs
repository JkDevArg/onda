//! H.264 en los formatos que piden FLV y RTMP: separa el Annex B que entrega
//! Media Foundation en NALUs, las pasa a AVCC (prefijo de longitud) y arma el
//! `AVCDecoderConfigurationRecord` de la cabecera de secuencia.

/// NALUs de un flujo Annex B, sin el start code (de 3 o 4 bytes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    // Posiciones justo después de cada `00 00 01`.
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nalus = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // Una NALU no acaba en 0x00: los ceros del final son del start code de
        // 4 bytes siguiente (o relleno).
        let mut nalu = &data[start..end.max(start)];
        while let [rest @ .., 0] = nalu {
            nalu = rest;
        }
        if !nalu.is_empty() {
            nalus.push(nalu);
        }
    }
    nalus
}

/// Tipo de una NALU (los 5 bits bajos de su primer byte).
pub fn nal_type(nalu: &[u8]) -> u8 {
    nalu.first().map_or(0, |b| b & 0x1F)
}

/// Escribe `nalus` en AVCC (longitud de 4 bytes big-endian). Omite SPS, PPS y
/// AUD (tipos 7, 8 y 9): van en la cabecera de secuencia o sobran en FLV.
pub fn to_avcc(nalus: &[&[u8]], out: &mut Vec<u8>) {
    for nalu in nalus.iter().filter(|n| !matches!(nal_type(n), 7..=9)) {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
}

/// `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15) con una SPS y una PPS.
pub fn avc_decoder_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile = |i: usize| sps.get(i).copied().unwrap_or(0);
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    // Versión 1; perfil, compatibilidad y nivel de la SPS; longitudes de 4 bytes.
    out.extend_from_slice(&[1, profile(1), profile(2), profile(3), 0xFF, 0xE1]);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(0x01);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_3_and_4_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3, 3];
        assert_eq!(split_annexb(&data), [&[0x67, 1][..], &[0x68, 2], &[0x65, 3, 3]]);
    }

    #[test]
    fn avcc_drops_sps_pps_aud() {
        let nalus: [&[u8]; 4] = [&[0x09, 0xF0], &[0x67, 0x64, 0x00], &[0x68, 0xEE], &[0x65, 0xAA, 0xBB]];
        let mut out = Vec::new();
        to_avcc(&nalus, &mut out);
        assert_eq!(out, [0, 0, 0, 3, 0x65, 0xAA, 0xBB]);
    }

    #[test]
    fn decoder_config_layout() {
        let config = avc_decoder_config(&[0x67, 0x64, 0x00, 0x28, 0xAC], &[0x68, 0xEE]);
        assert_eq!(&config[..8], &[1, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x05]);
        assert_eq!(&config[8..13], &[0x67, 0x64, 0x00, 0x28, 0xAC]);
        assert_eq!(&config[13..], &[0x01, 0x00, 0x02, 0x68, 0xEE]);
    }
}
