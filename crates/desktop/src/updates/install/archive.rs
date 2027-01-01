//! Decode only the two ordinary, top-level files produced by release.yml.
//! Archive paths, links and permissions are never applied to the installation.
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;

use anyhow::{Result, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use super::names;

const MAX_BINARY: u64 = 1024 * 1024 * 1024;

pub(super) fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn extract(stage: &Path, name: &str, size: u64, input: impl Read) -> Result<()> {
    if name == "LICENSE-APACHE" {
        ensure!(size <= 65536);
        return Ok(());
    }
    let [desktop, server] = names();
    ensure!(
        name == desktop || name == server,
        "Unexpected archive entry"
    );
    ensure!((1..=MAX_BINARY).contains(&size));
    let mut out = File::create_new(stage.join(name))?;
    ensure!(io::copy(&mut input.take(size + 1), &mut out)? == size);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    out.sync_all()?;
    Ok(())
}

pub(super) fn unpack(mut file: File, stage: &Path, expected: &str, zip: bool) -> Result<()> {
    ensure!(digest(&mut file)? == expected, "Update checksum changed");
    file.rewind()?;
    if zip {
        let mut archive = zip::ZipArchive::new(file)?;
        ensure!((2..=3).contains(&archive.len()));
        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            ensure!(entry.is_file() && !entry.is_symlink());
            let name = entry.name()?.into_owned();
            extract(stage, &name, entry.size(), entry)?;
        }
    } else {
        let mut archive = tar::Archive::new(GzDecoder::new(file));
        for (i, entry) in archive.entries()?.enumerate() {
            let entry = entry?;
            ensure!(i < 3 && entry.header().entry_type().is_file());
            let name = std::str::from_utf8(&entry.path_bytes())?.to_owned();
            extract(stage, &name, entry.size(), entry)?;
        }
    }
    for name in names() {
        ensure!(stage.join(name).is_file(), "Incomplete desktop update");
    }
    Ok(())
}
