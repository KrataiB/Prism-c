use prism_sdk::VideoFrame;

use crate::VtError;

pub(super) fn from_yuv422p(frame: &VideoFrame, output: &mut Vec<u8>) -> Result<(), VtError> {
    let (width, height) = (usize::from(frame.width), usize::from(frame.height));
    let luma_len = width * height;
    let chroma_width = width / 2;
    if width == 0
        || height == 0
        || width % 2 != 0
        || height % 2 != 0
        || frame.y.len() != luma_len
        || frame.u.len() != luma_len / 2
        || frame.v.len() != luma_len / 2
    {
        return Err(VtError::InvalidConfig(
            "invalid planar frame for NV12 conversion",
        ));
    }
    let needed = luma_len
        .checked_add(luma_len / 2)
        .ok_or(VtError::InvalidConfig("NV12 frame size overflow"))?;
    output
        .try_reserve(needed.saturating_sub(output.len()))
        .map_err(|_| VtError::Codec("could not allocate NV12 conversion buffer".to_owned()))?;
    output.resize(needed, 0);
    let (y, uv) = output.split_at_mut(luma_len);
    y.copy_from_slice(&frame.y);
    for (row, (u, v)) in uv
        .chunks_exact_mut(width)
        .zip(frame.u.chunks_exact(width).zip(frame.v.chunks_exact(width)))
    {
        let (top_u, bottom_u) = u.split_at(chroma_width);
        let (top_v, bottom_v) = v.split_at(chroma_width);
        for (i, sample) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *sample = [
                (u16::from(top_u[i]) + u16::from(bottom_u[i])).div_ceil(2) as u8,
                (u16::from(top_v[i]) + u16::from(bottom_v[i])).div_ceil(2) as u8,
            ];
        }
    }
    Ok(())
}

pub(super) fn to_yuv422p(data: &[u8], width: u16, height: u16, pts: u32) -> Option<VideoFrame> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return None;
    }
    let (w, h) = (usize::from(width), usize::from(height));
    let luma_len = w * h;
    let (y, uv) = data.split_at_checked(luma_len)?;
    let uv = uv.get(..luma_len / 2)?;
    let mut u = vec![0; luma_len / 2];
    let mut v = vec![0; luma_len / 2];
    for ((u_rows, v_rows), row) in u
        .chunks_exact_mut(w)
        .zip(v.chunks_exact_mut(w))
        .zip(uv.chunks_exact(w))
    {
        let (top_u, bottom_u) = u_rows.split_at_mut(w / 2);
        let (top_v, bottom_v) = v_rows.split_at_mut(w / 2);
        for (i, &[u, v]) in row.as_chunks::<2>().0.iter().enumerate() {
            top_u[i] = u;
            bottom_u[i] = u;
            top_v[i] = v;
            bottom_v[i] = v;
        }
    }
    VideoFrame::from_planes(width, height, y.to_vec(), u, v, pts).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_reuses_storage_and_preserves_rounded_chroma_and_pts() {
        let frame = VideoFrame::from_planes(
            4,
            2,
            vec![3; 8],
            vec![50, 111, 51, 113],
            vec![10, 232, 11, 230],
            911,
        )
        .unwrap();
        let mut packed = vec![0xff; 64];
        let initial = packed.as_ptr();
        from_yuv422p(&frame, &mut packed).unwrap();
        assert_eq!(packed.as_ptr(), initial);
        assert_eq!(&packed[..], &[3, 3, 3, 3, 3, 3, 3, 3, 51, 11, 112, 231]);
        let decoded = to_yuv422p(&packed, 4, 2, 911).unwrap();
        assert_eq!(decoded.y, frame.y);
        assert_eq!(decoded.u, [51, 112, 51, 112]);
        assert_eq!(decoded.v, [11, 231, 11, 231]);
        assert_eq!(decoded.pts_90khz, 911);
        assert!(to_yuv422p(&packed[..11], 4, 2, 911).is_none());
    }
}
