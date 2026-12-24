//! Shared synthetic source and unchanged quality metric for both the
//! end-to-end fidelity gate and isolated encoder comparisons.
use super::VideoFrame;
pub(super) fn scene(id: u32) -> VideoFrame {
    let mut picture = VideoFrame::synthetic_1080p(id);
    let mut state = 37_u32;
    for (i, y) in picture.y.iter_mut().enumerate() {
        let (x, row) = (i % 1920, i / 1920);
        let offset = x + id as usize * 11;
        if (340..660).contains(&row) {
            // Moving diagonal fine detail with deterministic sensor noise.
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *y = 16 + ((offset + row * 2) % 210) as u8 + (state >> 29) as u8;
        } else if row > 800 && (offset % 41 < 3 || row % 37 < 3) {
            *y = 235;
        }
    }
    picture
}

// Nonoverlapping 8x8 blocks, population covariance, 8-bit dynamic range.
pub(super) fn ssim(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), 1920 * 1080);
    assert_eq!(a.len(), b.len());
    let mut sum = 0.0;
    let mut bands = [(0.0, 0.0, 0.0); 9];
    for row in (0..1080).step_by(8) {
        let band = [16, 144, 288, 416, 544, 688, 816, 944, 1080].partition_point(|&end| end <= row);
        for col in (0..1920).step_by(8) {
            let mut moments = [0.0; 5];
            for j in row..row + 8 {
                for i in j * 1920 + col..j * 1920 + col + 8 {
                    let (x, y) = (f64::from(a[i]), f64::from(b[i]));
                    for (m, value) in moments.iter_mut().zip([x, y, x * x, y * y, x * y]) {
                        *m += value / 64.0;
                    }
                }
            }
            let [x, y, xx, yy, xy] = moments;
            let c1 = 2.55_f64.powi(2);
            let c2 = 7.65_f64.powi(2);
            let score = (2.0 * x * y + c1) * (2.0 * (xy - x * y) + c2)
                / ((x * x + y * y + c1) * (xx - x * x + yy - y * y + c2));
            sum += score;
            bands[band].0 += score;
            bands[band].1 += xx + yy - 2.0 * xy;
            bands[band].2 += 1.0;
        }
    }
    let detail = bands.map(|(score, mse, blocks)| (score / blocks, mse / blocks));
    eprintln!("strip SSIM-Y and MSE-Y {detail:.5?}");
    sum / (240.0 * 135.0)
}
