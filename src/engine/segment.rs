//! Quitar el fondo de la cámara sin croma. Pendiente en Windows (fase 3: ONNX
//! Runtime + DirectML); por ahora no se publica máscara y la cámara se ve
//! entera. Se conserva el suavizado temporal, que es independiente del modelo.
//! La versión de macOS (Vision) está en upstream (`src/engine/segment.rs`).

use super::capture::{FrameSlot, MaskedSlot};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// Calidad «rápida» (menos CPU) en vez de «equilibrada».
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    /// `active`: si alguien usa los frames. Mientras no, no se calcula la máscara.
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let _ = (input, active);
        super::not_yet_on_windows("quitar fondo", "sin modelo de segmentación");
        Self { output: Arc::new(MaskedSlot::default()), fast, stop: Arc::new(AtomicBool::new(false)) }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Peso de la máscara nueva donde la imagen está quieta: Vision duda frame a
/// frame en lo ambiguo (el micro, un objeto con cara) y eso se ve como parpadeo.
#[allow(dead_code)]
const STILL_WEIGHT: f32 = 0.2;
/// Diferencia de luma (0-255) que se considera ruido del sensor…
#[allow(dead_code)]
const LUMA_NOISE: f32 = 6.0;
/// …y a partir de la que es movimiento real: ahí manda la máscara nueva, sin estela.
#[allow(dead_code)]
const LUMA_MOTION: f32 = 30.0;

/// Mezcla la máscara nueva con la acumulada: mucho donde la imagen está quieta
/// (quita el parpadeo) y nada donde se mueve (sin estela). Sin luma (formato
/// desconocido) se mezcla a medias.
#[allow(dead_code)]
fn smooth(value: &mut [f32], prev_luma: &mut [u8], mask: &[u8], luma: Option<&[u8]>) {
    for i in 0..value.len() {
        let weight = match luma {
            Some(luma) => {
                let delta = luma[i].abs_diff(prev_luma[i]) as f32;
                prev_luma[i] = luma[i];
                let motion = ((delta - LUMA_NOISE) / (LUMA_MOTION - LUMA_NOISE)).clamp(0.0, 1.0);
                STILL_WEIGHT + (1.0 - STILL_WEIGHT) * motion
            }
            None => 0.5,
        };
        value[i] += (mask[i] as f32 / 255.0 - value[i]) * weight;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// El micro aparece y desaparece en frames alternos con la imagen quieta.
    #[test]
    fn still_flicker_settles_instead_of_blinking() {
        let (mut value, mut luma) = (vec![1.0], vec![100]);
        let mut seen = Vec::new();
        for i in 0..40 {
            let mask = if i % 2 == 0 { 0 } else { 255 };
            smooth(&mut value, &mut luma, &[mask], Some(&[102]));
            seen.push(value[0]);
        }
        let tail = &seen[20..];
        let (lo, hi) = tail.iter().fold((1.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        assert!(hi - lo < 0.25, "oscila entre {lo} y {hi}");
    }

    #[test]
    fn motion_follows_the_new_mask_at_once() {
        let (mut value, mut luma) = (vec![1.0], vec![40]);
        smooth(&mut value, &mut luma, &[0], Some(&[160]));
        assert!(value[0] < 0.01, "estela: {}", value[0]);
        assert_eq!(luma[0], 160);
    }

    #[test]
    fn sensor_noise_counts_as_still() {
        let (mut value, mut luma) = (vec![0.0], vec![50]);
        smooth(&mut value, &mut luma, &[255], Some(&[54]));
        assert!((value[0] - STILL_WEIGHT).abs() < 1e-6);
    }
}
