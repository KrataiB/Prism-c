//! One Studio picture, two independent loopback subscriptions, timed
//! stereo silence and tally. This example needs no camera or GPU.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use prism_sdk::{
    AudioCodec, CodecKind, FramePolicy, JpegXsConfig, KeyIdentity, MediaCadence, Publisher,
    StreamConfig, Subscription, Tally, VideoFrame,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn watch(config: StreamConfig, tally: Tally) -> Result<u32> {
    let mut viewer = Subscription::connect(config, true)?;
    viewer.set_tally(tally)?;
    let receiver = viewer.receiver();
    // Allow a cold start in this one-picture example. Set a fixed live
    // deadline when playing an ongoing feed.
    receiver.set_frame_policy(FramePolicy::DropIncomplete, Duration::from_secs(2));
    let picture = receiver.recv_frame(5000)?.ok_or("video timeout")?;
    if !picture.is_complete() {
        return Err("incomplete picture".into());
    }
    let audio = receiver
        .pop_audio_for(picture.pts_90khz, 0)
        .ok_or("missing audio")?;
    if audio.codec != AudioCodec::Lpcm16 || audio.data.len() != 3200 {
        return Err("unexpected audio format".into());
    }
    if viewer.take_metadata().as_deref() != Some(b"Camera 1".as_slice()) {
        return Err("missing source label".into());
    }
    Ok(picture.pts_90khz)
}

fn main() -> Result<()> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let codec = CodecKind::JpegXs(JpegXsConfig::default());
    let mut publisher = Publisher::new();
    let mut viewers = Vec::new();
    for program in [true, false] {
        // Use a fresh key pair per endpoint for this local example.
        // A deployed listener loads a saved identity and a verified peer key.
        let source = KeyIdentity::generate()?;
        let monitor = KeyIdentity::generate()?;
        let monitor_key = monitor.public_key();
        let mut client =
            StreamConfig::default_1080p60(address, monitor, source.public_key(), codec);
        let server = StreamConfig::default_1080p60(address, source, monitor_key, codec);
        let port = Publisher::bind(server, true)?;
        client.peer_addr = Some(SocketAddr::new(address.ip(), port.local_port()?));
        let tally = Tally {
            program,
            preview: !program,
        };
        viewers.push(thread::spawn(move || watch(client, tally)));
        publisher.attach(port.accept()?)?;
    }

    let until = Instant::now() + Duration::from_secs(3);
    while publisher.tally()
        != (Tally {
            program: true,
            preview: true,
        })
    {
        if Instant::now() >= until {
            return Err("missing tally".into());
        }
        thread::sleep(Duration::from_millis(2));
    }

    let clock = MediaCadence::new(60, 1, 48_000, 0)?;
    let timing = clock.at(1)?;
    let mut picture = VideoFrame::synthetic_1080p(1);
    picture.pts_90khz = timing.pts_90khz;
    // At 60 fps one picture spans 800 stereo samples at 48 kHz.
    let silence: Arc<[u8]> = vec![0; timing.audio_frames as usize * 2 * 2].into();
    let count = viewers.len();
    if publisher.send_metadata(b"Camera 1")? != count
        || publisher.send_audio(AudioCodec::Lpcm16, picture.pts_90khz, silence)? != count
        || publisher.send_studio(&picture, 225_000)? != count
        || !publisher.wait_for_sent(1, Duration::from_secs(3))?
    {
        return Err("viewer queue or transport failed".into());
    }
    for viewer in viewers {
        let pts = viewer.join().map_err(|_| "viewer thread stopped")??;
        if pts != picture.pts_90khz {
            return Err("timestamp mismatch".into());
        }
    }
    println!("Both viewers received the Studio picture, audio and metadata.");
    Ok(())
}
