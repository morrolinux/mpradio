//! Compare the decoder against libsbc's `sbcdec` output (see tools/gen-sbc-vectors.sh).

use std::path::PathBuf;

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)
}

/// Returns (gain that best maps ours onto the reference, SNR in dB after that gain).
fn compare(name: &str) -> (f64, f64, usize) {
    let sbc = std::fs::read(data(&format!("{name}.sbc"))).unwrap();
    let reference: Vec<i16> = std::fs::read(data(&format!("{name}.s16le")))
        .unwrap()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut dec = sbc::Decoder::new();
    let mut ours = Vec::new();
    sbc::decode_stream(&sbc, &mut dec, &mut ours).unwrap();
    assert_eq!(ours.len(), reference.len(), "{name}: sample count");

    let (mut xy, mut xx) = (0f64, 0f64);
    for (&a, &b) in ours.iter().zip(&reference) {
        xy += a as f64 * b as f64;
        xx += a as f64 * a as f64;
    }
    let gain = xy / xx;
    let (mut sig, mut err) = (0f64, 0f64);
    for (&a, &b) in ours.iter().zip(&reference) {
        sig += (b as f64).powi(2);
        err += (b as f64 - a as f64).powi(2);
    }
    (gain, 10.0 * (sig / err.max(1e-9)).log10(), ours.len())
}

macro_rules! vector {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            let (gain, snr, n) = compare($name);
            eprintln!("{}: {} samples, gain {:.5}, SNR {:.1} dB", $name, n, gain, snr);
            assert!((gain - 1.0).abs() < 0.01, "{}: gain {gain}", $name);
            assert!(snr > 70.0, "{}: SNR {snr} dB", $name);
        }
    };
}

vector!(joint_44k_8sb, "joint_44k_8sb_16blk_bp53");
vector!(stereo_48k_8sb_snr, "stereo_48k_8sb_16blk_bp35_snr");
vector!(dual_44k_4sb, "dual_44k_4sb_8blk_bp20");
vector!(mono_32k_8sb, "mono_32k_8sb_12blk_bp30");
vector!(mono_16k_4sb_snr, "mono_16k_4sb_4blk_bp10_snr");
vector!(joint_44k_4sb, "joint_44k_4sb_16blk_bp32");

#[test]
fn detects_corruption() {
    let mut sbc = std::fs::read(data("joint_44k_8sb_16blk_bp53.sbc")).unwrap();
    sbc[5] ^= 0x40; // flip a scale factor bit
    let mut dec = sbc::Decoder::new();
    let mut out = Vec::new();
    assert_eq!(dec.decode_frame(&sbc, &mut out).unwrap_err(), sbc::Error::BadCrc);
}
