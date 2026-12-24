//! Rust SDK for low-latency video over IP and PXV recording with Prism.
//!
//! For a known destination, connect a [`Sender`] to a bound [`Receiver`].
//! For a switcher or monitor, bind a [`Publisher`] and connect a
//! [`Subscription`] for each viewer. The publisher shares one rendition
//! among up to four unicast sessions. A separate publisher can serve preview.
//!
//! Native video preserves i422 or NV12 samples. Enable `jpegxs` for
//! fixed-budget Studio pictures and `discovery` for IPv4 mDNS. Use
//! [`CodecKind::External`] for application-supplied access units. Exchange
//! verified public keys before connecting, including for discovered peers.
//! [`PxvWriter`] records raw pictures and their original 90 kHz timestamps.
//!
//! # Quickstart
//!
//! Bind the receiver before connecting the sender. Each endpoint owns its
//! session on one thread. Use persistent, verified peer keys outside loopback.
//!
//! ```
//! use std::net::{Ipv4Addr, SocketAddr};
//! use prism_sdk::{CodecKind, KeyIdentity, Receiver, Sender, StreamConfig, VideoFrame};
//!
//! let tx_id = KeyIdentity::generate()?;
//! let rx_id = KeyIdentity::generate()?;
//! let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());
//! let codec = CodecKind::Lossless;
//!
//! let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
//! let bound = Receiver::bind(StreamConfig::default_1080p60(bind, rx_id, tx_pub, codec))?;
//! let mut tx_cfg = StreamConfig::default_1080p60(bind, tx_id, rx_pub, codec);
//! tx_cfg.peer_addr = Some(SocketAddr::new(bind.ip(), bound.local_port()?));
//!
//! let source = VideoFrame::synthetic_1080p(1);
//! let rx_handle = std::thread::spawn(move || bound.accept()?.recv_frame(2_000));
//! let mut sender = Sender::connect(tx_cfg)?;
//! sender.send_frame(&source)?;
//! let received = rx_handle.join().unwrap()?.expect("timed out waiting for video");
//! assert!(received.is_complete());
//! assert_eq!(received.pts_90khz, source.pts_90khz);
//! assert!(received.frame == source);
//! # Ok::<(), prism_sdk::SdkError>(())
//! ```

#[cfg(all(feature = "jpegxs", test))]
#[path = "../tests/support/studio_scene.rs"]
mod studio_scene;

mod cadence;
pub mod codec;
#[cfg(feature = "discovery")]
pub use prism_platform::discovery;
pub mod config;
pub mod error;
mod format;
pub mod frame;
mod live;
pub use live::{BoundSource, Publisher, Subscription, Tally, ViewerStats};
pub mod pxv;
mod rate;
pub mod receiver;
pub mod recovery;
pub mod sender;
#[cfg(any(feature = "jpegxs", test))]
mod workers;

pub use cadence::{FrameTiming, MediaCadence};
#[cfg(feature = "jpegxs")]
pub use codec::JpegXsCodec;
pub use codec::{ExternalCodec, LosslessAdapter, RawCodec, VideoCodec};
pub use config::{
    CodecKind, KeyIdentity, ReceiverStats, SenderStats, StreamConfig, parse_psk_hex,
    parse_public_key_hex,
};
#[cfg(feature = "jpegxs")]
pub use config::{JpegXsConfig, StudioProfile};
pub use error::{Result, SdkError};
pub use format::{ColorMatrix, ColorRange, FrameBuffer, StreamCapabilities, VideoFormat};
pub use frame::{DecodedStrip, ReceivedFrame, ReceivedFrameBuffer, VideoFrame};
pub use prism::crypto::Zeroizing;
pub use prism::media::sender::FecMode;
pub use prism::protocol::{
    AudioCodec, BurstGroupSize, CipherSuite, CodecProfile, GeometryId, PixelFormat,
};
pub use pxv::{
    PXV_FRAME_PREFIX_SIZE, PXV_HEADER_SIZE, PXV_MAGIC, PXV_VERSION, PxvHeader, PxvReader,
    PxvWriter, is_pxv_file,
};
pub use rate::{NetworkStats, RateControlConfig, RateRecommendation};
pub use receiver::{
    AudioFrame, BoundReceiver, FramePolicy, LiveStats, ReceivedAccessUnit, Receiver,
};
pub use sender::{SendFrameReport, Sender};

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::thread;

    fn loopback_addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    #[test]
    fn sender_and_receiver_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Sender>();
        assert_send::<Receiver>();
        assert_send::<BoundReceiver>();
    }

    #[test]
    fn sdk_lossless_with_burst_fec_and_drop() {
        let tx_id = KeyIdentity::generate().unwrap();
        let rx_id = KeyIdentity::generate().unwrap();
        let tx_pub = tx_id.public_key();
        let rx_pub = rx_id.public_key();

        let rx_cfg =
            StreamConfig::default_1080p60(loopback_addr(0), rx_id, tx_pub, CodecKind::Lossless);
        let bound = Receiver::bind(rx_cfg).unwrap();
        let rx_addr = loopback_addr(bound.local_port().unwrap());

        let mut tx_cfg =
            StreamConfig::default_1080p60(loopback_addr(0), tx_id, rx_pub, CodecKind::Lossless);
        tx_cfg.peer_addr = Some(rx_addr);
        tx_cfg.drop_rate = 0.01;

        let rx_thread = thread::spawn(move || {
            let mut rx = bound.accept().unwrap();
            rx.set_frame_policy(
                FramePolicy::DropIncomplete,
                std::time::Duration::from_secs(2),
            );
            let got = rx.recv_frame(1500).unwrap().expect("expected frame");
            let st = rx.stats();
            rx.close();
            (got, st)
        });

        let mut tx = Sender::connect(tx_cfg).unwrap();
        let src = VideoFrame::synthetic_1080p(0);
        tx.send_frame(&src).unwrap();
        let (got, rx_stats) = rx_thread.join().unwrap();
        let tx_stats = tx.stats();
        tx.close();

        assert!(
            got.is_complete(),
            "got {}/{} strips",
            got.completed_strips,
            got.expected_strips
        );
        assert_eq!(0, got.frame.quality_against(&src).3);
        assert!(rx_stats.feedback_sent >= 1);
        assert!(tx_stats.packets_sent > 0);
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn sdk_end_to_end_jpegxs_parallel_loopback() {
        let tx_id = KeyIdentity::generate().unwrap();
        let rx_id = KeyIdentity::generate().unwrap();
        let tx_pub = tx_id.public_key();
        let rx_pub = rx_id.public_key();

        let codec = CodecKind::JpegXs(JpegXsConfig {
            quantization: 3,
            levels_x: 5,
            levels_y: 2,
            parallel_strips: true,
        });
        let rx_cfg = StreamConfig::default_1080p60(loopback_addr(0), rx_id, tx_pub, codec);
        let bound = Receiver::bind(rx_cfg).unwrap();
        let rx_addr = loopback_addr(bound.local_port().unwrap());

        let mut tx_cfg = StreamConfig::default_1080p60(loopback_addr(0), tx_id, rx_pub, codec);
        tx_cfg.peer_addr = Some(rx_addr);

        let rx_thread = thread::spawn(move || {
            let mut rx = bound.accept().unwrap();
            rx.set_frame_policy(
                FramePolicy::DropIncomplete,
                std::time::Duration::from_secs(2),
            );
            let got = rx.recv_frame(1500).unwrap().expect("expected jpegxs frame");
            rx.close();
            got
        });

        let mut tx = Sender::connect(tx_cfg).unwrap();
        let src = VideoFrame::synthetic_1080p(1);
        let rep = tx.send_frame(&src).unwrap();
        let got = rx_thread.join().unwrap();
        tx.close();

        assert!(got.is_complete());
        let (py, pu, pv, _) = got.frame.quality_against(&src);
        assert!(
            py > 40.0 && pu > 40.0 && pv > 40.0,
            "unexpectedly low JPEG XS PSNR (Y={py:.2}, U={pu:.2}, V={pv:.2} dB)"
        );
        assert!(
            rep.coded_bytes < 1_000_000,
            "unexpectedly large frame: {}",
            rep.coded_bytes
        );
    }
}
