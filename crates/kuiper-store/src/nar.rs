use crate::{Error, Result, narinfo::NarInfo, store_name};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

macro_rules! bail {
    ($($arg:tt)*) => {
        return Err(Error::Invalid(format!($($arg)*)))
    };
}

pub(crate) const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

pub(crate) fn nix32(bytes: &[u8]) -> String {
    let len = (bytes.len() * 8).div_ceil(5);
    let mut s = String::with_capacity(len);
    for n in (0..len).rev() {
        let b = n * 5;
        let i = b / 8;
        let j = b % 8;
        let lo = (bytes[i] as u16) >> j;
        let hi = if i + 1 < bytes.len() {
            (bytes[i + 1] as u16) << (8 - j)
        } else {
            0
        };
        s.push(NIX32[((lo | hi) & 0x1f) as usize] as char);
    }
    s
}

struct HashReader<R> {
    inner: R,
    hash: Sha256,
    n: u64,
}
impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.hash.update(&buf[..k]);
        self.n += k as u64;
        Ok(k)
    }
}

fn read_u64(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn skip_pad(r: &mut impl Read, len: u64) -> Result<()> {
    let pad = (8 - len % 8) % 8;
    let mut b = [0u8; 8];
    r.read_exact(&mut b[..pad as usize])?;
    if b.iter().any(|&x| x != 0) {
        bail!("NAR: non-zero padding");
    }
    Ok(())
}
fn read_bytes(r: &mut impl Read, max: u64) -> Result<Vec<u8>> {
    let len = read_u64(r)?;
    if len > max {
        bail!("NAR: string of {len} bytes");
    }
    let mut v = vec![0u8; len as usize];
    r.read_exact(&mut v)?;
    skip_pad(r, len)?;
    Ok(v)
}
fn expect(r: &mut impl Read, s: &str) -> Result<()> {
    let got = read_bytes(r, 4096)?;
    if got != s.as_bytes() {
        bail!(
            "NAR: expected {s:?}, got {:?}",
            String::from_utf8_lossy(&got)
        );
    }
    Ok(())
}

/// Unpacks one NAR node at `dest`. Directories stay writable until the
/// caller seals the tree.
fn unpack_node(r: &mut impl Read, dest: &Path, depth: u16) -> Result<bool> {
    if depth > 256 {
        bail!("NAR: directory nesting too deep");
    }
    expect(r, "(")?;
    expect(r, "type")?;
    let ty = read_bytes(r, 64)?;
    let is_dir = ty == b"directory";
    // A directory root uses the staging directory itself. Other root types
    // stay inside it until publication.
    let leaf = dest.join("node");
    let dest = if depth == 0 && !is_dir { &leaf } else { dest };
    match ty.as_slice() {
        b"regular" => {
            let mut tag = read_bytes(r, 64)?;
            let mut exec = false;
            if tag == b"executable" {
                exec = true;
                expect(r, "")?;
                tag = read_bytes(r, 64)?;
            }
            if tag != b"contents" {
                bail!("NAR: expected contents");
            }
            let len = read_u64(r)?;
            let mut out = fs::File::create_new(dest)?;
            let copied = io::copy(&mut r.take(len), &mut out)?;
            if copied != len {
                bail!("NAR: short file");
            }
            skip_pad(r, len)?;
            out.set_permissions(fs::Permissions::from_mode(if exec { 0o555 } else { 0o444 }))?;
            expect(r, ")")?;
        }
        b"symlink" => {
            expect(r, "target")?;
            let target = read_bytes(r, 4096)?;
            symlink(OsStr::from_bytes(&target), dest)?;
            expect(r, ")")?;
        }
        b"directory" => {
            if depth != 0 {
                fs::create_dir(dest)?;
            }
            let mut prev: Option<Vec<u8>> = None;
            loop {
                let tag = read_bytes(r, 64)?;
                if tag == b")" {
                    break;
                }
                if tag != b"entry" {
                    bail!("NAR: expected entry");
                }
                expect(r, "(")?;
                expect(r, "name")?;
                let name = read_bytes(r, 255)?;
                if name.is_empty()
                    || name == b"."
                    || name == b".."
                    || name.contains(&b'/')
                    || name.contains(&0)
                {
                    bail!("NAR: bad entry name {:?}", String::from_utf8_lossy(&name));
                }
                if prev.as_ref().is_some_and(|p| *p >= name) {
                    bail!("NAR: entries out of order");
                }
                expect(r, "node")?;
                let child = dest.join(OsStr::from_bytes(&name));
                unpack_node(r, &child, depth + 1)?;
                expect(r, ")")?;
                prev = Some(name);
            }
        }
        other => bail!("NAR: unknown type {:?}", String::from_utf8_lossy(other)),
    }
    Ok(is_dir)
}

pub(crate) fn seal(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for e in fs::read_dir(path)? {
            seal(&e?.path())?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o555))?;
    }
    Ok(())
}

pub(crate) fn unseal(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        for e in fs::read_dir(path)? {
            unseal(&e?.path())?;
        }
    }
    Ok(())
}

pub(crate) fn realise(store: &Path, info: &NarInfo, archive: impl Read) -> Result<()> {
    let name = store_name(&info.path)?;
    let mut archive = HashReader {
        inner: archive.take(info.file_size.saturating_add(1)),
        hash: Sha256::new(),
        n: 0,
    };
    let mut file = tempfile::tempfile_in(store)?;
    io::copy(&mut archive, &mut file)?;
    if archive.n != info.file_size || sha256(archive.hash) != info.file_hash {
        bail!("{name}: archive size or FileHash mismatch");
    }
    file.rewind()?;
    let decoder: Box<dyn Read> = match info.compression.as_str() {
        "xz" => Box::new(xz2::read::XzDecoder::new(file)),
        "zstd" => Box::new(zstd::stream::read::Decoder::new(file)?),
        "none" => Box::new(file),
        c => bail!("{name}: unsupported compression {c}"),
    };
    let mut nar = HashReader {
        inner: decoder.take(info.nar_size.saturating_add(1)),
        hash: Sha256::new(),
        n: 0,
    };
    let tmp = tempfile::Builder::new().prefix(".tmp-").tempdir_in(store)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let result = (|| {
        expect(&mut nar, "nix-archive-1")?;
        let dir = unpack_node(&mut nar, tmp.path(), 0)?;
        if nar.read(&mut [0])? != 0 {
            bail!("{name}: trailing NAR data");
        }
        if nar.n != info.nar_size || sha256(nar.hash) != info.nar_hash {
            bail!("{name}: NarSize or NarHash mismatch");
        }
        let leaf = tmp.path().join("node");
        let tree = if dir { tmp.path() } else { &leaf };
        seal(tree)?;
        match fs::rename(tree, store.join(name)) {
            Ok(()) => Ok(dir),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) && store.join(name).symlink_metadata().is_ok() =>
            {
                unseal(tmp.path())?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    })();
    match result {
        Ok(true) => {
            let _ = tmp.keep();
        }
        Ok(false) => {}
        Err(e) => {
            unseal(tmp.path())?;
            return Err(e);
        }
    }
    Ok(())
}

fn sha256(hash: Sha256) -> String {
    format!("sha256:{}", nix32(&hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(nar: &mut Vec<u8>, bytes: &[u8]) {
        nar.extend((bytes.len() as u64).to_le_bytes());
        nar.extend(bytes);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }

    fn directory(name: &[u8]) -> Vec<u8> {
        let mut archive = Vec::new();
        for part in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"directory",
            b"entry",
            b"(",
            b"name",
            name,
            b"node",
            b"(",
            b"type",
            b"regular",
            b"executable",
            b"",
            b"contents",
            b"run",
            b")",
            b")",
            b"entry",
            b"(",
            b"name",
            b"link",
            b"node",
            b"(",
            b"type",
            b"symlink",
            b"target",
            name,
            b")",
            b")",
            b")",
        ] {
            field(&mut archive, part);
        }
        archive
    }

    fn info(nar: &[u8], file: &[u8], compression: &str) -> NarInfo {
        NarInfo {
            path: "/nix/store/00000000000000000000000000000000-fixture".into(),
            url: "nar/fixture".into(),
            compression: compression.into(),
            file_hash: sha256(Sha256::new_with_prefix(file)),
            file_size: file.len() as u64,
            nar_hash: sha256(Sha256::new_with_prefix(nar)),
            nar_size: nar.len() as u64,
            references: vec![],
        }
    }

    #[test]
    fn known_nix_base32() {
        assert_eq!(
            nix32(&Sha256::digest(b"")),
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        );
    }

    #[test]
    fn unpacks_and_seals_zstd_and_xz() -> Result<()> {
        use std::io::Write;
        let nar = directory(b"bin");
        let zstd = zstd::stream::encode_all(&nar[..], 1)?;
        let mut xz = xz2::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(&nar)?;
        for (compression, data) in [("zstd", zstd), ("xz", xz.finish()?)] {
            let dir = tempfile::tempdir()?;
            let info = info(&nar, &data, compression);
            realise(dir.path(), &info, &data[..])?;
            let out = dir.path().join(store_name(&info.path)?);
            assert_eq!(out.metadata()?.permissions().mode() & 0o777, 0o555);
            assert_eq!(
                out.join("bin").metadata()?.permissions().mode() & 0o777,
                0o555
            );
            assert_eq!(fs::read_link(out.join("link"))?, Path::new("bin"));
            assert_eq!(fs::read(out.join("link"))?, b"run");
            unseal(&out)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_archives_without_leaving_store_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nar = directory(b"bin");
        let mut expected = info(&nar, &nar, "none");
        expected.nar_size += 1;
        assert!(realise(dir.path(), &expected, &nar[..]).is_err());
        expected.nar_size -= 1;
        expected.nar_hash.push('0');
        assert!(realise(dir.path(), &expected, &nar[..]).is_err());
        expected.nar_hash.pop();
        expected.file_hash.push('0');
        assert!(realise(dir.path(), &expected, &nar[..]).is_err());
        for name in [b"../outside".as_slice(), b"z-out-of-order", b".."] {
            let bad = directory(name);
            assert!(realise(dir.path(), &info(&bad, &bad, "none"), &bad[..]).is_err());
        }
        let mut trailing = nar.clone();
        trailing.push(0);
        assert!(
            realise(
                dir.path(),
                &info(&trailing, &trailing, "none"),
                &trailing[..]
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }
}
