//! Zip files: directory, streaming reader and writer, zip64, safe extraction.

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use rsh_core::datetime::DateTime;
use std::fs::File;
use std::io::{Cursor, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END64: u32 = 0x0606_4b50;
const LOCATOR64: u32 = 0x0706_4b50;
const MAX32: u64 = 0xffff_ffff;

pub fn invalid(m: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, m.into())
}

#[derive(Clone, Default)]
pub struct Entry {
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub crc: u32,
    pub packed: u64,
    pub size: u64,
    pub offset: u64,
    /// Date and time as stored: DOS date in the upper half.
    pub time: u32,
    pub attrs: u32,
    pub comment: String,
}
impl Entry {
    pub fn is_dir(&self) -> bool {
        self.name.ends_with(['/', '\\'])
    }
    pub fn encrypted(&self) -> bool {
        self.flags & 1 != 0
    }
    /// Local clock time in ticks; invalid dates count as 1980-01-01.
    pub fn modified(&self) -> i64 {
        let (d, t) = ((self.time >> 16) as i64, (self.time & 0xffff) as i64);
        DateTime::ymd_hms(1980 + (d >> 9), d >> 5 & 15, d & 31, t >> 11, t >> 5 & 63, (t & 31) * 2).or_else(|| DateTime::ymd(1980, 1, 1)).map_or(0, |d| d.ticks)
    }
}

/// Packs a local clock time; the format covers 1980 to 2107 in steps of two seconds.
pub fn dos_time(d: &DateTime) -> u32 {
    let (y, m, day) = d.date();
    if !(1980..=2107).contains(&y) {
        return 0x0021_0000;
    }
    let date = ((y - 1980) as u32) << 9 | m << 5 | day;
    date << 16 | (d.hour() as u32) << 11 | (d.minute() as u32) << 5 | d.second() as u32 / 2
}

pub trait Seekable: Read + Seek {}
impl<T: Read + Seek> Seekable for T {}
pub type Source = Box<dyn Seekable>;

fn u16_at(b: &[u8], i: usize) -> u16 {
    b.get(i..i + 2).map_or(0, |x| u16::from_le_bytes(x.try_into().unwrap()))
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    b.get(i..i + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()))
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    b.get(i..i + 8).map_or(0, |x| u64::from_le_bytes(x.try_into().unwrap()))
}
fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Reads the central directory: the entries and the archive comment.
pub fn read_directory(r: &mut Source) -> Result<(Vec<Entry>, String)> {
    let len = r.seek(SeekFrom::End(0))?;
    // The end record is followed by a comment of at most 64 KiB.
    let n = len.min(22 + 0xffff);
    r.seek(SeekFrom::Start(len - n))?;
    let mut tail = vec![0; n as usize];
    r.read_exact(&mut tail)?;
    let lost = || invalid("End of Central Directory record could not be found.");
    let at = (0..tail.len().saturating_sub(21)).rev().find(|&i| u32_at(&tail, i) == END && i + 22 + u16_at(&tail, i + 20) as usize <= tail.len()).ok_or_else(lost)?;
    let e = &tail[at..];
    let (mut count, mut size, mut start) = (u16_at(e, 10) as u64, u32_at(e, 12) as u64, u32_at(e, 16) as u64);
    let comment = text(&e[22..22 + u16_at(e, 20) as usize]);
    let end = len - n + at as u64;
    if (count == 0xffff || size == MAX32 || start == MAX32) && end >= 20 {
        let mut l = [0; 20];
        r.seek(SeekFrom::Start(end - 20))?;
        r.read_exact(&mut l)?;
        if u32_at(&l, 0) == LOCATOR64 {
            let mut z = [0; 56];
            r.seek(SeekFrom::Start(u64_at(&l, 8)))?;
            r.read_exact(&mut z)?;
            if u32_at(&z, 0) != END64 {
                return Err(lost());
            }
            (count, size, start) = (u64_at(&z, 32), u64_at(&z, 40), u64_at(&z, 48));
        }
    }
    let bad = || invalid("Central Directory corrupt.");
    if start.checked_add(size).is_none_or(|e| e > len) {
        return Err(bad());
    }
    r.seek(SeekFrom::Start(start))?;
    let mut d = vec![0; size as usize];
    r.read_exact(&mut d)?;
    let (mut v, mut i) = (vec![], 0usize);
    while v.len() < count as usize {
        let h = d.get(i..i + 46).ok_or_else(bad)?;
        if u32_at(h, 0) != CENTRAL {
            return Err(bad());
        }
        let (nl, xl, cl) = (u16_at(h, 28) as usize, u16_at(h, 30) as usize, u16_at(h, 32) as usize);
        let rest = d.get(i + 46..i + 46 + nl + xl + cl).ok_or_else(bad)?;
        let mut x = Entry {
            name: text(&rest[..nl]),
            flags: u16_at(h, 8),
            method: u16_at(h, 10),
            time: u32_at(h, 12),
            crc: u32_at(h, 16),
            packed: u32_at(h, 20) as u64,
            size: u32_at(h, 24) as u64,
            attrs: u32_at(h, 38),
            offset: u32_at(h, 42) as u64,
            comment: text(&rest[nl + xl..]),
        };
        // Large values live in the zip64 block, in this order, only when needed.
        let mut ex = &rest[nl..nl + xl];
        while ex.len() >= 4 {
            let (id, n) = (u16_at(ex, 0), u16_at(ex, 2) as usize);
            let Some(body) = ex.get(4..4 + n) else { break };
            if id == 1 {
                let mut k = 0;
                for f in [&mut x.size, &mut x.packed, &mut x.offset] {
                    if *f == MAX32 && k + 8 <= body.len() {
                        *f = u64_at(body, k);
                        k += 8;
                    }
                }
            }
            ex = &ex[4 + n..];
        }
        v.push(x);
        i += 46 + nl + xl + cl;
    }
    Ok((v, comment))
}

/// Moves to the packed data of an entry.
fn data_start(r: &mut Source, e: &Entry) -> Result<()> {
    let mut h = [0; 30];
    r.seek(SeekFrom::Start(e.offset))?;
    r.read_exact(&mut h)?;
    if u32_at(&h, 0) != LOCAL {
        return Err(invalid("A local file header is corrupt."));
    }
    r.seek(SeekFrom::Start(e.offset + 30 + u16_at(&h, 26) as u64 + u16_at(&h, 28) as u64))?;
    Ok(())
}

/// Unpacks an entry into `out`; never writes more than the directory announces.
pub fn unpack(r: &mut Source, e: &Entry, out: &mut dyn Write, tick: &mut dyn FnMut() -> bool) -> Result<()> {
    if e.encrypted() {
        return Err(invalid("The archive entry is encrypted, which is not supported."));
    }
    data_start(r, e)?;
    let raw = r.take(e.packed);
    let mut src: Box<dyn Read> = match e.method {
        0 => Box::new(raw),
        8 => Box::new(DeflateDecoder::new(raw)),
        _ => return Err(invalid("The archive entry was compressed using an unsupported compression method.")),
    };
    let broken = || invalid("Found invalid data while decoding.");
    let wrong = || invalid("The CRC32 checksum of the extracted data does not match the expected value from the archive.");
    let (mut crc, mut n) = (Crc::new(), 0u64);
    let mut b = vec![0; 1 << 16];
    loop {
        let k = src.read(&mut b).map_err(|x| if matches!(x.kind(), ErrorKind::InvalidInput | ErrorKind::InvalidData | ErrorKind::UnexpectedEof) { broken() } else { x })?;
        if k == 0 {
            break;
        }
        n += k as u64;
        if n > e.size {
            return Err(wrong());
        }
        crc.update(&b[..k]);
        out.write_all(&b[..k])?;
        if !tick() {
            return Err(Error::from(ErrorKind::Interrupted));
        }
    }
    if n != e.size || crc.sum() != e.crc {
        return Err(wrong());
    }
    Ok(())
}

pub fn unpack_vec(r: &mut Source, e: &Entry) -> Result<Vec<u8>> {
    let mut v = Vec::with_capacity(e.size.min(1 << 24) as usize);
    unpack(r, e, &mut v, &mut || true)?;
    Ok(v)
}

pub fn open(p: &str) -> Result<Source> {
    Ok(Box::new(std::io::BufReader::new(File::open(p)?)))
}
pub fn memory(b: Vec<u8>) -> Source {
    Box::new(Cursor::new(b))
}

// ---- writing ------------------------------------------------------------------

/// Level as .NET names it.
#[derive(Clone, Copy, PartialEq)]
pub enum Level {
    Optimal,
    Fastest,
    Store,
    Smallest,
}
impl Level {
    pub fn named(t: &str) -> Level {
        match t.to_ascii_lowercase().as_str() {
            "fastest" | "1" => Level::Fastest,
            "nocompression" | "2" => Level::Store,
            "smallestsize" | "3" => Level::Smallest,
            _ => Level::Optimal,
        }
    }
    pub fn deflate(self) -> Compression {
        Compression::new(match self {
            Level::Optimal => 6,
            Level::Fastest => 1,
            Level::Store => 0,
            Level::Smallest => 9,
        })
    }
}

pub struct Writer<W: Write + Seek> {
    w: W,
    pub done: Vec<Entry>,
    pub comment: String,
}

struct Count<'a, W: Write>(&'a mut W, u64);
impl<W: Write> Write for Count<'_, W> {
    fn write(&mut self, b: &[u8]) -> Result<usize> {
        let n = self.0.write(b)?;
        self.1 += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}

impl<W: Write + Seek> Writer<W> {
    pub fn new(w: W) -> Self {
        Writer { w, done: vec![], comment: String::new() }
    }
    /// Local header; `big` reserves room for 64-bit sizes.
    fn local(&mut self, e: &Entry, big: bool) -> Result<()> {
        let mut h = vec![];
        h.extend(LOCAL.to_le_bytes());
        h.extend(if big { 45u16 } else { 20 }.to_le_bytes());
        h.extend(e.flags.to_le_bytes());
        h.extend(e.method.to_le_bytes());
        h.extend(e.time.to_le_bytes());
        h.extend(e.crc.to_le_bytes());
        h.extend((if big { MAX32 } else { e.packed } as u32).to_le_bytes());
        h.extend((if big { MAX32 } else { e.size } as u32).to_le_bytes());
        h.extend((e.name.len() as u16).to_le_bytes());
        h.extend(if big { 20u16 } else { 0 }.to_le_bytes());
        h.extend(e.name.as_bytes());
        if big {
            h.extend(1u16.to_le_bytes());
            h.extend(16u16.to_le_bytes());
            h.extend(e.size.to_le_bytes());
            h.extend(e.packed.to_le_bytes());
        }
        self.w.write_all(&h)
    }
    /// Adds an entry from a stream. `hint` is the expected size.
    pub fn add(&mut self, mut e: Entry, src: &mut dyn Read, hint: u64, level: Level, tick: &mut dyn FnMut() -> bool) -> Result<()> {
        if e.name.len() > 0xffff {
            return Err(invalid("The name of an entry is too long."));
        }
        e.flags = if e.name.is_ascii() { 0 } else { 0x800 };
        let dir = e.is_dir() && hint == 0;
        e.method = if level == Level::Store || dir { 0 } else { 8 };
        e.offset = self.w.stream_position()?;
        let big = hint >= MAX32 - (MAX32 >> 8);
        self.local(&e, big)?;
        let (mut crc, mut n) = (Crc::new(), 0u64);
        let mut b = vec![0; 1 << 16];
        let mut c = Count(&mut self.w, 0);
        let mut feed = |out: &mut dyn Write| -> Result<()> {
            loop {
                let k = match src.read(&mut b) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    r => r?,
                };
                if k == 0 {
                    return Ok(());
                }
                n += k as u64;
                crc.update(&b[..k]);
                out.write_all(&b[..k])?;
                if !tick() {
                    return Err(Error::other("interrupted"));
                }
            }
        };
        if e.method == 0 {
            feed(&mut c)?;
        } else {
            let mut z = DeflateEncoder::new(&mut c, level.deflate());
            feed(&mut z)?;
            z.finish()?;
        }
        e.packed = c.1;
        e.size = n;
        e.crc = crc.sum();
        if n == 0 && e.method == 8 {
            // Nothing to compress: drop the empty deflate block.
            e.packed = 0;
            e.method = 0;
        }
        if !big && (e.size >= MAX32 || e.packed >= MAX32) {
            return Err(invalid("The file grew beyond 4 GB while it was compressed."));
        }
        let end = self.w.stream_position()?;
        self.w.seek(SeekFrom::Start(e.offset))?;
        self.local(&e, big)?;
        let data = self.w.stream_position()?;
        self.w.seek(SeekFrom::Start(if e.packed == 0 { data } else { end }))?;
        self.done.push(e);
        Ok(())
    }
    /// Takes over an entry of another archive without unpacking it.
    pub fn copy(&mut self, r: &mut Source, e: &Entry) -> Result<()> {
        data_start(r, e)?;
        let mut n = e.clone();
        // The sizes are known, so no descriptor follows the data.
        n.flags &= !8;
        n.offset = self.w.stream_position()?;
        let big = n.size >= MAX32 || n.packed >= MAX32;
        self.local(&n, big)?;
        if std::io::copy(&mut r.take(e.packed), &mut self.w)? != e.packed {
            return Err(invalid("A local file header is corrupt."));
        }
        self.done.push(n);
        Ok(())
    }
    /// Writes the central directory.
    pub fn finish(mut self) -> Result<W> {
        let start = self.w.stream_position()?;
        for e in &self.done {
            let mut x = vec![];
            for v in [e.size, e.packed, e.offset] {
                if v >= MAX32 {
                    x.extend(v.to_le_bytes());
                }
            }
            let cut = |v: u64| (v.min(MAX32) as u32).to_le_bytes();
            let mut h = vec![];
            h.extend(CENTRAL.to_le_bytes());
            let need = if x.is_empty() { 20u16 } else { 45 };
            h.extend(need.to_le_bytes());
            h.extend(need.to_le_bytes());
            h.extend(e.flags.to_le_bytes());
            h.extend(e.method.to_le_bytes());
            h.extend(e.time.to_le_bytes());
            h.extend(e.crc.to_le_bytes());
            h.extend(cut(e.packed));
            h.extend(cut(e.size));
            h.extend((e.name.len() as u16).to_le_bytes());
            h.extend((if x.is_empty() { 0 } else { x.len() as u16 + 4 }).to_le_bytes());
            h.extend((e.comment.len().min(0xffff) as u16).to_le_bytes());
            h.extend([0; 4]);
            h.extend(e.attrs.to_le_bytes());
            h.extend(cut(e.offset));
            h.extend(e.name.as_bytes());
            if !x.is_empty() {
                h.extend(1u16.to_le_bytes());
                h.extend((x.len() as u16).to_le_bytes());
                h.extend(x);
            }
            h.extend(&e.comment.as_bytes()[..e.comment.len().min(0xffff)]);
            self.w.write_all(&h)?;
        }
        let end = self.w.stream_position()?;
        let (n, size) = (self.done.len() as u64, end - start);
        let mut t = vec![];
        if n >= 0xffff || size >= MAX32 || start >= MAX32 {
            t.extend(END64.to_le_bytes());
            t.extend(44u64.to_le_bytes());
            t.extend(45u16.to_le_bytes());
            t.extend(45u16.to_le_bytes());
            t.extend([0; 8]);
            for v in [n, n, size, start] {
                t.extend(v.to_le_bytes());
            }
            t.extend(LOCATOR64.to_le_bytes());
            t.extend([0; 4]);
            t.extend(end.to_le_bytes());
            t.extend(1u32.to_le_bytes());
        }
        t.extend(END.to_le_bytes());
        t.extend([0; 4]);
        let c = n.min(0xffff) as u16;
        t.extend(c.to_le_bytes());
        t.extend(c.to_le_bytes());
        t.extend((size.min(MAX32) as u32).to_le_bytes());
        t.extend((start.min(MAX32) as u32).to_le_bytes());
        let k = self.comment.len().min(0xffff);
        t.extend((k as u16).to_le_bytes());
        t.extend(&self.comment.as_bytes()[..k]);
        self.w.write_all(&t)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

// ---- extraction -----------------------------------------------------------------

/// Where an entry goes below `dir`, or `None` when it would leave the folder.
pub fn target(dir: &Path, name: &str) -> Option<PathBuf> {
    let mut p = dir.to_path_buf();
    let n = name.replace('\\', "/");
    if n.starts_with('/') {
        return None;
    }
    let mut depth = 0;
    for part in n.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                p.pop();
            }
            t => {
                // Characters Windows does not allow become underscores, which
                // also defuses drive letters and alternate data streams.
                let t: String = t.chars().map(|c| if c < ' ' || cfg!(windows) && "\"*:<>?|".contains(c) { '_' } else { c }).collect();
                let t = if cfg!(windows) { t.trim_end_matches([' ', '.']) } else { &t };
                if t.is_empty() {
                    return None;
                }
                p.push(t);
                depth += 1;
            }
        }
    }
    Some(p)
}

/// A folder on the way that leads elsewhere, such as a junction.
fn detour(dir: &Path, p: &Path) -> bool {
    p.ancestors().take_while(|a| *a != dir && a.starts_with(dir)).any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
}

/// Unpacks one entry below `dir`. Returns the path of a created file.
pub fn extract(r: &mut Source, e: &Entry, dir: &Path, overwrite: bool, tick: &mut dyn FnMut() -> bool) -> Result<Option<PathBuf>> {
    let outside = || Error::other("Extracting Zip entry would have resulted in a file outside the specified destination directory.");
    let p = target(dir, &e.name).ok_or_else(outside)?;
    if e.is_dir() {
        if e.size != 0 {
            return Err(Error::other("Zip entry name ends in directory separator character but contains data."));
        }
        std::fs::create_dir_all(&p)?;
        return Ok(None);
    }
    if p == dir || detour(dir, &p) {
        return Err(outside());
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    write_file(r, e, &p, overwrite, tick)?;
    Ok(Some(p))
}

pub fn write_file(r: &mut Source, e: &Entry, p: &Path, overwrite: bool, tick: &mut dyn FnMut() -> bool) -> Result<()> {
    if !overwrite && p.exists() {
        return Err(Error::new(ErrorKind::AlreadyExists, format!("The file '{}' already exists.", p.display())));
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    let mut f = if overwrite { o.create(true).truncate(true) } else { o.create_new(true) }.open(p)?;
    if let Err(x) = unpack(r, e, &mut f, tick) {
        // Do not leave half a file behind.
        drop(f);
        let _ = std::fs::remove_file(p);
        return Err(x);
    }
    let t = DateTime::local(e.modified()).to_system();
    let _ = f.set_times(std::fs::FileTimes::new().set_modified(t));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(n: &str) -> Entry {
        Entry { name: n.into(), time: 0x5c9c_6000, ..Default::default() }
    }

    #[test]
    fn round_trip_and_update() {
        let mut w = Writer::new(Cursor::new(vec![]));
        let long = b"abc".repeat(50_000);
        for (n, d, l) in [("a.txt", &long[..], Level::Optimal), ("d/", b"", Level::Optimal), ("\u{fc}.bin", b"xyz", Level::Store), ("none", b"", Level::Fastest)] {
            w.add(named(n), &mut &d[..], d.len() as u64, l, &mut || true).unwrap();
        }
        let mut s = memory(w.finish().unwrap().into_inner());
        let (l, _) = read_directory(&mut s).unwrap();
        assert_eq!(l.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a.txt", "d/", "\u{fc}.bin", "none"]);
        assert_eq!(unpack_vec(&mut s, &l[0]).unwrap(), long);
        // Copied entries keep their content.
        let mut w = Writer::new(Cursor::new(vec![]));
        for e in &l {
            w.copy(&mut s, e).unwrap();
        }
        let mut s = memory(w.finish().unwrap().into_inner());
        let (l, _) = read_directory(&mut s).unwrap();
        assert_eq!(unpack_vec(&mut s, &l[0]).unwrap(), long);
        assert_eq!(unpack_vec(&mut s, &l[2]).unwrap(), b"xyz");
        assert!(unpack_vec(&mut s, &l[3]).unwrap().is_empty());
    }

    #[test]
    fn many_entries_need_zip64() {
        let mut w = Writer::new(Cursor::new(vec![]));
        for i in 0..70_000 {
            w.add(named(&format!("f{i}")), &mut std::io::empty(), 0, Level::Store, &mut || true).unwrap();
        }
        let (l, _) = read_directory(&mut memory(w.finish().unwrap().into_inner())).unwrap();
        assert_eq!(l.len(), 70_000);
        assert_eq!(l[69_999].name, "f69999");
    }

    #[test]
    fn names_stay_inside_the_folder() {
        let d = Path::new("base");
        for n in ["../x", "a/../../x", "..\\x", "/x", "\\\\server\\share\\x", "a/ /x", "a/.../x"] {
            assert!(target(d, n).is_none_or(|p| !cfg!(windows) && p.starts_with(d)), "{n}");
        }
        assert_eq!(target(d, "a/../b/./c").unwrap(), d.join("b").join("c"));
        #[cfg(windows)]
        assert_eq!(target(d, "C:/x").unwrap(), d.join("C_").join("x"));
    }

    #[test]
    fn damaged_archives_are_rejected() {
        let mut w = Writer::new(Cursor::new(vec![]));
        w.add(named("a"), &mut &b"hello hello hello"[..], 17, Level::Optimal, &mut || true).unwrap();
        let good = w.finish().unwrap().into_inner();
        for cut in 0..good.len() {
            assert!(read_directory(&mut memory(good[..cut].to_vec())).is_err());
        }
        for i in 0..good.len() {
            let mut b = good.clone();
            b[i] ^= 0x55;
            let mut s = memory(b);
            if let Ok((l, _)) = read_directory(&mut s) {
                l.iter().for_each(|e| drop(unpack_vec(&mut s, e)));
            }
        }
    }
}
