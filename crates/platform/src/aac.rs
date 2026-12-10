// SPDX-License-Identifier: GPL-3.0-only
//! Codificador AAC-LC. Provisional (Task 3): la Task 10 lo implementa sobre el
//! MFT AAC de Media Foundation con esta misma API.

/// Codificador AAC-LC que entrega frames crudos (sin ADTS).
pub struct AacEncoder {
    _private: (),
}

/// Código de error: todavía no implementado en Windows.
pub const NOT_IMPLEMENTED: i32 = -1;

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    pub fn new(
        _sample_rate: u32,
        _output_rate: u32,
        _channels: u32,
        _frames_per_packet: u32,
        _bitrate_bps: u32,
    ) -> Result<Self, i32> {
        Err(NOT_IMPLEMENTED)
    }

    /// Frames de entrada que el codificador retrasa al principio (priming).
    pub fn leading_frames(&self) -> u32 {
        0
    }

    /// Codifica un bloque de `frames_per_packet` frames intercalados.
    pub fn encode(&mut self, _pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        Err(NOT_IMPLEMENTED)
    }

    /// Descarta el estado interno (tras una discontinuidad).
    pub fn reset(&mut self) {}
}
