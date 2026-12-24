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
    let mut start = 0;
    let mut sum = 0.0;
    let detail = [16, 144, 288, 416, 544, 688, 816, 944, 1080].map(|row| {
        let end = row * 1920;
        let metrics = measure(&a[start..end], &b[start..end], |s| sum += s);
        start = end;
        metrics
    });
    eprintln!("strip SSIM-Y and MSE-Y {detail:.5?}");
    sum / (240.0 * 135.0)
}

// All Studio boundaries fall on complete 8x8 blocks.
pub(super) fn strip_metrics(a: &[u8], b: &[u8]) -> (f64, f64) {
    measure(a, b, |_| {})
}

fn measure(a: &[u8], b: &[u8], mut include: impl FnMut(f64)) -> (f64, f64) {
    assert_eq!(a.len(), b.len());
    assert!(!a.is_empty() && a.len().is_multiple_of(1920 * 8));
    let (mut sum, mut mse, mut blocks) = (0.0, 0.0, 0.0);
    for row in (0..a.len() / 1920).step_by(8) {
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
            include(score);
            sum += score;
            mse += xx + yy - 2.0 * xy;
            blocks += 1.0;
        }
    }
    (sum / blocks, mse / blocks)
}
