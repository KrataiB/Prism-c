//! Shared synthetic source and unchanged quality metric for both the
//! end-to-end fidelity gate and isolated encoder comparisons.
use super::VideoFrame;
pub(super) fn scene(id: u32) -> VideoFrame {
    VideoFrame::synthetic_detail_1080p(id)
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
