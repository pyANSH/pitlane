//! The backup file: a plain header, then AES-256-GCM frames (key from the passphrase with PBKDF2-HMAC-SHA256).
//!
//!   header  "FORGEBAK" | version u16 | kdf u8 | iterations u32 | salt 16 | nonce prefix 7 | chunk size u32
//!   frames  length u32 | ciphertext + tag   (each up to `chunk size` of plain bytes)
//!
//! Frames, not one sealed blob, because a database can be bigger than memory should hold. Every frame is sealed with
//! the whole header as its associated data and a nonce of prefix + frame number + "last frame" flag, so a changed
//! header, a reordered, dropped or added frame and a cut-off file all fail to open. Wrong passphrase and changed file
//! look the same to GCM on the first frame; the error says both.

use ring::{aead, pbkdf2};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;

const MAGIC: &[u8; 8] = b"FORGEBAK";
/// The newest file layout this Forge can read.
pub const VERSION: u16 = 1;
const KDF_PBKDF2_SHA256: u8 = 1;
/// OWASP's figure for PBKDF2-HMAC-SHA256.
pub const ITERATIONS: u32 = 600_000;
// A damaged header must neither weaken the check nor make Forge spin for minutes before saying no.
const MIN_ITERATIONS: u32 = 100_000;
const MAX_ITERATIONS: u32 = 20_000_000;
const CHUNK: u32 = 1 << 20;
const MAX_CHUNK: u32 = 1 << 24;
const HEADER_LEN: usize = 8 + 2 + 1 + 4 + 16 + 7 + 4;
const TAG: usize = 16;

/// Shortest passphrase a backup can be made with.
pub const MIN_PASSPHRASE: usize = 12;

pub const NOT_A_BACKUP: &str = "That file isn't a Forge backup.";
pub const NEWER: &str = "This backup was made by a newer Forge. Update Forge on this computer, then try again.";
pub const WRONG: &str = "That passphrase doesn't open this backup, or the file has been changed.";
pub const DAMAGED: &str = "This backup file is incomplete or has been changed, so it can't be used.";

fn invalid(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m)
}

/// What the header says and the key both directions share.
struct Frames {
    key: aead::LessSafeKey,
    header: [u8; HEADER_LEN],
    prefix: [u8; 7],
    number: u32,
}

impl Frames {
    fn new(header: [u8; HEADER_LEN], passphrase: &str, iterations: u32, salt: &[u8], prefix: [u8; 7]) -> Result<Self, String> {
        let mut key = [0u8; 32];
        let n = NonZeroU32::new(iterations).ok_or(NOT_A_BACKUP)?;
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, n, salt, passphrase.as_bytes(), &mut key);
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &key).map_err(|_| "couldn't set up encryption")?;
        Ok(Frames { key: aead::LessSafeKey::new(unbound), header, prefix, number: 0 })
    }

    fn nonce(&self, last: bool) -> aead::Nonce {
        let mut n = [0u8; 12];
        n[..7].copy_from_slice(&self.prefix);
        n[7..11].copy_from_slice(&self.number.to_be_bytes());
        n[11] = last as u8;
        aead::Nonce::assume_unique_for_key(n)
    }
}

/// Writes the encrypted file. Call `finish`: without the last frame the file doesn't open.
pub struct Seal<W: Write> {
    w: W,
    frames: Frames,
    buf: Vec<u8>,
}

impl<W: Write> Seal<W> {
    pub fn new(mut w: W, passphrase: &str) -> Result<Self, String> {
        let salt: [u8; 16] = crate::vault::random_bytes();
        let prefix: [u8; 7] = crate::vault::random_bytes();
        let mut h = [0u8; HEADER_LEN];
        h[..8].copy_from_slice(MAGIC);
        h[8..10].copy_from_slice(&VERSION.to_be_bytes());
        h[10] = KDF_PBKDF2_SHA256;
        h[11..15].copy_from_slice(&ITERATIONS.to_be_bytes());
        h[15..31].copy_from_slice(&salt);
        h[31..38].copy_from_slice(&prefix);
        h[38..42].copy_from_slice(&CHUNK.to_be_bytes());
        w.write_all(&h).map_err(|x| x.to_string())?;
        Ok(Seal { w, frames: Frames::new(h, passphrase, ITERATIONS, &salt, prefix)?, buf: Vec::with_capacity(CHUNK as usize + TAG) })
    }

    fn emit(&mut self, last: bool) -> io::Result<()> {
        let nonce = self.frames.nonce(last);
        self.frames.key.seal_in_place_append_tag(nonce, aead::Aad::from(&self.frames.header[..]), &mut self.buf).map_err(|_| invalid("couldn't encrypt"))?;
        self.w.write_all(&(self.buf.len() as u32).to_be_bytes())?;
        self.w.write_all(&self.buf)?;
        self.buf.clear();
        self.frames.number = self.frames.number.checked_add(1).ok_or_else(|| invalid("the backup is too big"))?;
        Ok(())
    }

    /// The last frame (it may be empty), then the writer back.
    pub fn finish(mut self) -> io::Result<W> {
        self.emit(true)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

impl<W: Write> Write for Seal<W> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let total = data.len();
        while !data.is_empty() {
            let take = (CHUNK as usize - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == CHUNK as usize {
                self.emit(false)?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// Reads an encrypted file. A plain read that returns 0 means every frame, the last one included, checked out.
pub struct Open<R: Read> {
    r: R,
    frames: Frames,
    chunk: usize,
    plain: Vec<u8>,
    pos: usize,
    next_len: Option<u32>,
    ended: bool,
}

/// Up to 4 bytes of a frame length. None: the file ends cleanly here.
fn read_len(r: &mut impl Read) -> io::Result<Option<u32>> {
    let mut b = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut b[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(x) if x.kind() == io::ErrorKind::Interrupted => {}
            Err(x) => return Err(x),
        }
    }
    match got {
        0 => Ok(None),
        4 => Ok(Some(u32::from_be_bytes(b))),
        _ => Err(invalid(DAMAGED)),
    }
}

impl<R: Read> Open<R> {
    /// Checks the header and the first frame: a wrong passphrase stops here.
    pub fn new(mut r: R, passphrase: &str) -> Result<Self, String> {
        let mut h = [0u8; HEADER_LEN];
        if r.read_exact(&mut h).is_err() || &h[..8] != MAGIC {
            return Err(NOT_A_BACKUP.into());
        }
        let version = u16::from_be_bytes([h[8], h[9]]);
        if version > VERSION {
            return Err(NEWER.into());
        }
        let iterations = u32::from_be_bytes([h[11], h[12], h[13], h[14]]);
        let chunk = u32::from_be_bytes([h[38], h[39], h[40], h[41]]);
        if version == 0 || h[10] != KDF_PBKDF2_SHA256 || !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) || chunk == 0 || chunk > MAX_CHUNK {
            return Err(DAMAGED.into());
        }
        let mut prefix = [0u8; 7];
        prefix.copy_from_slice(&h[31..38]);
        let frames = Frames::new(h, passphrase, iterations, &h[15..31], prefix)?;
        let mut me = Open { r, frames, chunk: chunk as usize, plain: vec![], pos: 0, next_len: None, ended: false };
        me.next_len = read_len(&mut me.r).map_err(|x| x.to_string())?;
        if me.next_len.is_none() {
            return Err(DAMAGED.into());
        }
        me.fill().map_err(|x| x.to_string())?;
        Ok(me)
    }

    fn fill(&mut self) -> io::Result<()> {
        let Some(len) = self.next_len.take() else {
            // The file stopped where another frame had to follow: the frame before it wasn't sealed as the last.
            return Err(invalid(DAMAGED));
        };
        // A changed length must not ask for gigabytes of memory.
        if len as usize > self.chunk + TAG || (len as usize) < TAG {
            return Err(invalid(DAMAGED));
        }
        let mut ct = vec![0u8; len as usize];
        self.r.read_exact(&mut ct).map_err(|_| invalid(DAMAGED))?;
        self.next_len = read_len(&mut self.r)?;
        let last = self.next_len.is_none();
        let nonce = self.frames.nonce(last);
        let first = self.frames.number == 0;
        let n = self.frames.key.open_in_place(nonce, aead::Aad::from(&self.frames.header[..]), &mut ct).map_err(|_| invalid(if first { WRONG } else { DAMAGED }))?.len();
        ct.truncate(n);
        self.frames.number = self.frames.number.checked_add(1).ok_or_else(|| invalid(DAMAGED))?;
        self.plain = ct;
        self.pos = 0;
        self.ended = last;
        Ok(())
    }
}

impl<R: Read> Read for Open<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.plain.len() {
            if self.ended {
                return Ok(0);
            }
            self.fill()?;
        }
        let n = (self.plain.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery";

    fn sealed(plain: &[u8]) -> Vec<u8> {
        let mut s = Seal::new(Vec::new(), PASS).unwrap();
        s.write_all(plain).unwrap();
        s.finish().unwrap()
    }

    fn open_all(file: &[u8], pass: &str) -> Result<Vec<u8>, String> {
        let mut o = Open::new(file, pass)?;
        let mut out = vec![];
        o.read_to_end(&mut out).map_err(|x| x.to_string())?;
        Ok(out)
    }

    /// More than one frame, so reordering and cutting at a frame boundary can be tried.
    fn big() -> Vec<u8> {
        (0..(CHUNK as usize * 2 + 77)).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn round_trip_across_frames_and_at_exact_boundaries() {
        let plain = big();
        assert_eq!(open_all(&sealed(&plain), PASS).unwrap(), plain);
        for n in [0, 1, CHUNK as usize, CHUNK as usize * 2] {
            let p = vec![7u8; n];
            assert_eq!(open_all(&sealed(&p), PASS).unwrap(), p, "{n} bytes");
        }
    }

    #[test]
    fn wrong_passphrase_is_refused_with_a_plain_message() {
        assert_eq!(open_all(&sealed(b"hello"), "another long passphrase").unwrap_err(), WRONG);
    }

    #[test]
    fn every_flipped_region_is_refused() {
        let f = sealed(&big());
        // Header fields, first frame's length and body, a later frame, the very last byte.
        for at in [0, 9, 12, 20, 33, 39, HEADER_LEN + 1, HEADER_LEN + 40, HEADER_LEN + (CHUNK as usize) + 60, f.len() - 1] {
            let mut bad = f.clone();
            bad[at] ^= 0x40;
            assert!(open_all(&bad, PASS).is_err(), "byte {at}");
        }
    }

    #[test]
    fn cut_off_files_are_refused_even_at_a_frame_boundary() {
        let f = sealed(&big());
        let frame = 4 + CHUNK as usize + TAG;
        for keep in [0, 10, HEADER_LEN, HEADER_LEN + 2, HEADER_LEN + frame, HEADER_LEN + frame * 2, f.len() - 1] {
            assert!(open_all(&f[..keep], PASS).is_err(), "cut to {keep}");
        }
    }

    #[test]
    fn swapped_frames_and_extra_bytes_are_refused() {
        let f = sealed(&big());
        let frame = 4 + CHUNK as usize + TAG;
        let mut swapped = f[..HEADER_LEN].to_vec();
        swapped.extend_from_slice(&f[HEADER_LEN + frame..HEADER_LEN + frame * 2]);
        swapped.extend_from_slice(&f[HEADER_LEN..HEADER_LEN + frame]);
        swapped.extend_from_slice(&f[HEADER_LEN + frame * 2..]);
        assert!(open_all(&swapped, PASS).is_err());
        let mut longer = f.clone();
        longer.extend_from_slice(&[0, 0, 0, 20]);
        longer.extend_from_slice(&[1u8; 20]);
        assert!(open_all(&longer, PASS).is_err());
    }

    #[test]
    fn a_newer_layout_says_so_before_asking_anything_else() {
        let mut f = sealed(b"x");
        f[9] = (VERSION + 1) as u8;
        assert_eq!(open_all(&f, "whatever it may be").unwrap_err(), NEWER);
        assert_eq!(open_all(b"not a backup at all, just some text in a file", PASS).unwrap_err(), NOT_A_BACKUP);
    }

    #[test]
    fn a_damaged_work_factor_cannot_hang_or_weaken_the_check() {
        for work in [0u32, 1, MIN_ITERATIONS - 1, MAX_ITERATIONS + 1, u32::MAX] {
            let mut f = sealed(b"x");
            f[11..15].copy_from_slice(&work.to_be_bytes());
            assert_eq!(open_all(&f, PASS).unwrap_err(), DAMAGED, "{work}");
        }
    }

    #[test]
    fn the_plain_bytes_are_not_in_the_file() {
        let plain = b"hunter2-very-secret-canary".repeat(100);
        let f = sealed(&plain);
        assert!(!f.windows(26).any(|w| w == b"hunter2-very-secret-canary"));
    }
}
