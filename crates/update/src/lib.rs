//! Update files (`.mpu`): a new `mpradio` binary, compressed and signed.
//!
//! ```text
//! "MPRADIO1"                      8 bytes
//! Ed25519 signature              64 bytes, of everything after it
//! length of the manifest          4 bytes, little endian
//! manifest                        JSON, see [`Manifest`]
//! binary                          zlib
//! ```
//!
//! The signature is what makes an update trustworthy, however it arrived (USB
//! stick, plain download, Bluetooth). Nothing may act on an unverified file,
//! beyond reading its version to decide whether it is worth verifying.

use std::fmt;
use std::io::{self, Read};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use ed25519_dalek::{Signature, Signer};
pub use ed25519_dalek::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 8] = b"MPRADIO1";
const SIGNED_FROM: usize = 8 + 64;
const MANIFEST_MAX: usize = 4096;
/// Largest update file, and largest binary in it.
pub const FILE_MAX: usize = 16 << 20;
const BINARY_MAX: usize = 32 << 20;

/// The key releases are signed with (its secret half is a GitHub Actions secret).
pub fn release_key() -> VerifyingKey {
    parse_key(include_str!("release.pub")).expect("valid built-in key")
}

pub fn parse_key(hex: &str) -> Result<VerifyingKey> {
    Ok(VerifyingKey::from_bytes(&from_hex(hex)?)?)
}

pub fn parse_secret(hex: &str) -> Result<SigningKey> {
    Ok(SigningKey::from_bytes(&from_hex(hex)?))
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Result<[u8; 32]> {
    let s = s.trim();
    ensure!(s.len() == 64 && s.is_ascii(), "a key is 64 hexadecimal digits");
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| anyhow!("a key is 64 hexadecimal digits"))?;
    }
    Ok(out)
}

/// `major.minor.patch`
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version(pub u32, pub u32, pub u32);

impl FromStr for Version {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let n = s.trim().split('.').map(str::parse).collect::<Result<Vec<u32>, _>>();
        match n.as_deref() {
            Ok(&[a, b, c]) => Ok(Version(a, b, c)),
            _ => bail!("bad version {s:?}"),
        }
    }
}

impl TryFrom<String> for Version {
    type Error = anyhow::Error;
    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<Version> for String {
    fn from(v: Version) -> String {
        v.to_string()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: Version,
    /// `std::env::consts::ARCH` of the binary.
    pub arch: String,
    /// Oldest SD image whose system (kernel, BlueZ, ...) this binary works on.
    pub min_image: Version,
}

/// A verified update.
pub struct Update {
    pub manifest: Manifest,
    pub binary: Vec<u8>,
    /// Tells apart two builds of the same version.
    pub id: String,
}

pub fn pack(manifest: &Manifest, binary: &[u8], key: &SigningKey) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(manifest)?;
    ensure!(json.len() <= MANIFEST_MAX && binary.len() <= BINARY_MAX, "too big");
    let mut signed = (json.len() as u32).to_le_bytes().to_vec();
    signed.extend(json);
    signed.extend(miniz_oxide::deflate::compress_to_vec_zlib(binary, 10));
    let mut out = MAGIC.to_vec();
    out.extend(key.sign(&signed).to_bytes());
    out.extend(signed);
    ensure!(out.len() <= FILE_MAX, "too big");
    Ok(out)
}

/// The manifest at the start of a file, NOT verified.
pub fn peek(mut r: impl Read) -> Result<Manifest> {
    let mut head = [0; SIGNED_FROM + 4];
    r.read_exact(&mut head).context("not an update file")?;
    ensure!(head.starts_with(MAGIC), "not an update file");
    let len = u32::from_le_bytes(head[SIGNED_FROM..].try_into()?) as usize;
    ensure!(len <= MANIFEST_MAX, "not an update file");
    let mut json = vec![0; len];
    r.read_exact(&mut json).context("truncated")?;
    serde_json::from_slice(&json).context("bad manifest")
}

/// Read a whole file, up to [`FILE_MAX`].
pub fn read(r: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    r.take(FILE_MAX as u64 + 1).read_to_end(&mut data)?;
    if data.len() > FILE_MAX { Err(io::Error::other("file too big")) } else { Ok(data) }
}

/// Check the signature and unpack.
pub fn open(data: &[u8], key: &VerifyingKey) -> Result<Update> {
    ensure!(data.starts_with(MAGIC) && data.len() > SIGNED_FROM, "not an update file");
    let signature = Signature::from_slice(&data[MAGIC.len()..SIGNED_FROM])?;
    let signed = &data[SIGNED_FROM..];
    key.verify_strict(signed, &signature).map_err(|_| anyhow!("bad signature (damaged or not genuine)"))?;
    let manifest = peek(data)?;
    let len = u32::from_le_bytes(signed[..4].try_into()?) as usize;
    let binary = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&signed[4 + len..], BINARY_MAX)
        .map_err(|e| anyhow!("cannot unpack: {e}"))?;
    Ok(Update { manifest, binary, id: to_hex(&signature.to_bytes()[..4]) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Vec<u8>, SigningKey, Vec<u8>) {
        let key = SigningKey::from_bytes(&[7; 32]);
        let manifest = Manifest { version: Version(2, 10, 0), arch: "arm".into(), min_image: Version(2, 1, 0) };
        let binary: Vec<u8> = (0..5000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
        (pack(&manifest, &binary, &key).unwrap(), key, binary)
    }

    #[test]
    fn roundtrip() {
        let (file, key, binary) = sample();
        assert_eq!(peek(&file[..]).unwrap().version, Version(2, 10, 0));
        let u = open(&file, &key.verifying_key()).unwrap();
        assert_eq!(u.binary, binary);
        assert_eq!(u.manifest.arch, "arm");
    }

    #[test]
    fn any_change_is_refused() {
        let (file, key, _) = sample();
        let public = key.verifying_key();
        for i in 0..file.len().min(400) {
            let mut bad = file.clone();
            bad[i] ^= 1;
            assert!(open(&bad, &public).is_err(), "byte {i}");
        }
        for cut in [0, 7, 8, 71, 72, 75, 76, 100, file.len() - 1] {
            assert!(open(&file[..cut], &public).is_err(), "cut at {cut}");
        }
        let mut longer = file.clone();
        longer.push(0);
        assert!(open(&longer, &public).is_err());
        assert!(open(&file, &release_key()).is_err(), "signed by someone else");
    }

    #[test]
    fn versions_compare_as_numbers() {
        let v = |s: &str| s.parse::<Version>().unwrap();
        assert!(v("2.10.0") > v("2.9.9"));
        assert_eq!(v("2.1.0\n").to_string(), "2.1.0");
        for bad in ["", "2.1", "2.1.0.1", "2.1.x", "../../2.1.0", "v2.1.0"] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
    }
}
