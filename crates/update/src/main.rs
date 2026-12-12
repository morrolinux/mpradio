//! `mpradio-pack`: makes and checks update files on the build machine.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail};
use mpradio_update::{Manifest, open, pack, parse_secret, release_key, to_hex};

const USAGE: &str = "\
USAGE:
  mpradio-pack keygen SECRET_FILE       make a signing key; prints the public one,
                                        to store in crates/update/src/release.pub
  mpradio-pack pack BINARY VERSION ARCH MIN_IMAGE OUT.mpu
  mpradio-pack check FILE.mpu           verify with the built-in public key

pack signs with the key in $MPRADIO_SIGNING_KEY, or in the file named by
$MPRADIO_SIGNING_KEY_FILE. ARCH is 'arm' for the Raspberry Pi.";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["keygen", path] => {
            let mut seed = [0u8; 32];
            std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut seed)?;
            let secret = to_hex(&seed);
            // create_new: never overwrite a key.
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
            writeln!(f, "{secret}")?;
            f.sync_all()?;
            println!("{}", to_hex(parse_secret(&secret)?.verifying_key().as_bytes()));
        }
        ["pack", binary, version, arch, min_image, out] => {
            let secret = match std::env::var("MPRADIO_SIGNING_KEY") {
                Ok(k) if !k.is_empty() => k,
                _ => {
                    let path = std::env::var("MPRADIO_SIGNING_KEY_FILE").context("no signing key given")?;
                    std::fs::read_to_string(&path).with_context(|| path)?
                }
            };
            let manifest = Manifest { version: version.parse()?, arch: arch.into(), min_image: min_image.parse()? };
            let data = pack(&manifest, &std::fs::read(binary).context("binary")?, &parse_secret(&secret)?)?;
            // Radios would refuse it: find out now.
            open(&data, &release_key()).context("the signing key does not match release.pub")?;
            std::fs::write(out, &data)?;
            println!("{out}: {} bytes", data.len());
        }
        ["check", file] => {
            let u = open(&std::fs::read(file)?, &release_key())?;
            println!("{file}: good signature, {:?}, binary of {} bytes", u.manifest, u.binary.len());
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}
