//! Noise rev 34 fixed-seed vector helper.
//!
//! Prints `key=value` lines for one suite id (1..4) so
//! `tests/interop/verify_noise_interop.py` can cross-check an independent
//! implementation against `tests/fixtures/noise.json`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::ExitCode;

use prism::crypto::Zeroizing;
use prism::media::keys::MediaContext;
use prism::{noise, protocol};

fn push_hex_line(out: &mut String, label: &str, buf: &[u8]) {
    out.push_str(label);
    out.push('=');
    for b in buf {
        write!(out, "{b:02x}").unwrap();
    }
    out.push('\n');
}

fn generate_vector(suite_arg: &str) -> Result<String, String> {
    let sid_int: u32 = suite_arg
        .parse()
        .map_err(|_| "suite_id must be 1..4".to_owned())?;
    if !(1..=4).contains(&sid_int) {
        return Err("suite_id must be 1..4".to_owned());
    }
    let suite = protocol::CipherSuite::from_u8(sid_int as u8).expect("checked 1..4");

    let is_kp = noise::test_keypair_increment(0x10);
    let rs_kp = noise::test_keypair_increment(0x30);
    let ie_priv = noise::test_secret_increment(0x50);
    let re_priv = noise::test_secret_increment(0x70);
    let psk = noise::test_secret_increment(0x90);

    let confirm_code: u32 = 123_456;
    let prologue = noise::build_prologue(is_kp.public, rs_kp.public, confirm_code);
    let pay1 = b"prism-p3-msg1-test";
    let pay2 = b"prism-p3-msg2-test";

    let is_psk = noise::is_psk_suite(suite);
    let mut zero_rng = ZeroRng;
    let mut init_ns = noise::Handshake::new(
        suite,
        true,
        &is_kp,
        Some(rs_kp.public),
        is_psk.then_some(psk),
        prologue,
    )
    .map_err(|e| format!("noise init failed: {e}"))?;
    let mut resp_ns =
        noise::Handshake::new(suite, false, &rs_kp, None, is_psk.then_some(psk), prologue)
            .map_err(|e| format!("noise init failed: {e}"))?;
    init_ns.set_ephemeral(ie_priv);
    resp_ns.set_ephemeral(re_priv);

    let mut msg1 = Zeroizing::new([0u8; 256]);
    let mut msg2 = Zeroizing::new([0u8; 256]);
    let mut dec1 = [0u8; 256];
    let mut dec2 = [0u8; 256];

    let msg1_len = init_ns
        .write_msg1(pay1, msg1.as_mut(), &mut zero_rng)
        .map_err(|e| format!("write_msg1 failed: {e}"))?;
    resp_ns
        .read_msg1(&msg1[..msg1_len], Some(is_kp.public), &mut dec1)
        .map_err(|e| format!("read_msg1 failed: {e}"))?;
    let msg2_len = resp_ns
        .write_msg2(pay2, msg2.as_mut(), &mut zero_rng)
        .map_err(|e| format!("write_msg2 failed: {e}"))?;
    init_ns
        .read_msg2(&msg2[..msg2_len], &mut dec2)
        .map_err(|e| format!("read_msg2 failed: {e}"))?;

    let (c1, c2) = init_ns.split_keys_for_test();
    let secrets = noise::derive_media_secrets(init_ns.h, *c1, *c2);
    let ks = MediaContext::new(
        &secrets.master,
        &secrets.media_salt,
        secrets.session_id,
        noise::suite_to_p2_aead(suite),
        0,
        0,
    )
    .map_err(|e| format!("media context init failed: {e}"))?;

    let mut w = String::new();
    writeln!(w, "suite={sid_int}").unwrap();
    writeln!(w, "protocol={}", noise::protocol_name(suite)).unwrap();
    push_hex_line(&mut w, "prologue", &prologue);
    push_hex_line(&mut w, "is_pub", &is_kp.public);
    push_hex_line(&mut w, "rs_pub", &rs_kp.public);
    push_hex_line(&mut w, "msg1", &msg1[..msg1_len]);
    push_hex_line(&mut w, "msg2", &msg2[..msg2_len]);
    push_hex_line(&mut w, "h", &init_ns.h);
    push_hex_line(&mut w, "c1", c1);
    push_hex_line(&mut w, "c2", c2);
    push_hex_line(&mut w, "master", secrets.master.as_ref());
    push_hex_line(&mut w, "media_salt", secrets.media_salt.as_ref());
    writeln!(w, "session_id={:08x}", secrets.session_id).unwrap();
    push_hex_line(&mut w, "epoch0_key", ks.current_key_for_test());
    Ok(w)
}

struct ZeroRng;

impl prism::random::RandomSource for ZeroRng {
    fn fill(&mut self, out: &mut [u8]) -> Result<(), prism::types::Status> {
        out.fill(0);
        Ok(())
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 1 {
        eprintln!("Usage: noise-vector <1..4>");
        return ExitCode::FAILURE;
    }
    match generate_vector(&args[0]) {
        Ok(output) => {
            if std::io::stdout().write_all(output.as_bytes()).is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}
