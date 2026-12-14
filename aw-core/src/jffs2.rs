//! JFFS2 (userdata) extract / rebuild.
//!
//! Extract replays the node log like the kernel does (highest version wins, deletion dirents
//! remove names) and writes the live tree plus the same `manifest.tsv` format the SquashFS rootfs
//! uses. Rebuild writes a fresh image in `mkfs.jffs2` style: uncompressed page-sized data nodes
//! and a cleanmarker at the start of every erase block. Symlinks and special files are kept in
//! the manifest only.

use crate::host;
use crate::squash::{self, Entry, Manifest, MANIFEST, ORIGINAL_MANIFEST, VIRTUAL_SYMLINKS};
use crate::util::{md5_hex, rd_u32, wr_u32};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

const MAGIC: u16 = 0x1985;
const ACCURATE: u16 = 0x2000;
const INCOMPAT_OR_ROCOMPAT: u16 = 0x8000;
const DIRENT: u16 = 0xe001;
const INODE: u16 = 0xe002;
const CLEANMARKER: u16 = 0x2003;
const DIRENT_HDR: usize = 40;
const INODE_HDR: usize = 68;
const ROOT_INO: u32 = 1;
/// Manifest "compressor" tag; the manifest block size field holds the erase block size.
const TAG: &str = "jffs2";
// ponytail: fixed 64 KiB erase blocks as used by the F800's SPI NOR (cleanmarker spacing in
// both known dumps); detect from the image if another flash ever shows up.
const ERASE_SIZE: u32 = 0x10000;
/// Data nodes never cross a page boundary (4 KiB pages on ARM Linux).
const PAGE: usize = 4096;
/// Guard against absurd sizes from corrupted nodes.
const MAX_FILE: usize = 64 << 20;

const S_IFMT: u32 = 0o170000;
const TYPES: [(char, u32, u8); 7] = [
    ('d', 0o040000, 4),
    ('f', 0o100000, 8),
    ('l', 0o120000, 10),
    ('c', 0o020000, 2),
    ('b', 0o060000, 6),
    ('p', 0o010000, 1),
    ('s', 0o140000, 12),
];

/// JFFS2 CRC: CRC-32 (IEEE) seeded with 0 and without the final inversion.
fn crc(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(!0);
    h.update(data);
    !h.finalize()
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

struct InodeNode {
    version: u32,
    mode: u32,
    uid: u16,
    gid: u16,
    isize: u32,
    mtime: u32,
    offset: u32,
    data: Vec<u8>,
}

struct Dirent {
    version: u32,
    ino: u32,
}

#[derive(Default)]
struct Log {
    inodes: BTreeMap<u32, Vec<InodeNode>>,
    dirents: BTreeMap<(u32, Vec<u8>), Dirent>,
}

fn rtime(src: &[u8], dsize: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(dsize);
    let mut positions = [0usize; 256];
    let mut pos = 0;
    while out.len() < dsize {
        let (value, repeat) = match src.get(pos..pos + 2) {
            Some(&[v, r]) => (v, r),
            _ => bail!("truncated rtime data"),
        };
        pos += 2;
        out.push(value);
        let back = positions[value as usize];
        positions[value as usize] = out.len();
        // byte by byte: the copied range may overlap the bytes being appended
        for i in back..back + repeat as usize {
            let b = *out.get(i).context("corrupt rtime data")?;
            out.push(b);
        }
    }
    Ok(out)
}

fn decompress(compr: u8, src: &[u8], dsize: usize) -> Result<Vec<u8>> {
    let out = match compr {
        0 => src.to_vec(),
        1 => vec![0; dsize],
        2 => rtime(src, dsize)?,
        6 => {
            let mut out = Vec::with_capacity(dsize);
            flate2::read::ZlibDecoder::new(src).read_to_end(&mut out)?;
            out
        }
        n => bail!(
            "unsupported JFFS2 compression type {n} (none, zero, rtime and zlib are supported)"
        ),
    };
    if out.len() != dsize {
        bail!(
            "JFFS2 node decompressed to {} bytes, expected {dsize}",
            out.len()
        );
    }
    Ok(out)
}

/// Parse a dirent node; `None` for nodes the kernel would also reject (bad CRC, truncated).
fn parse_dirent(n: &[u8]) -> Option<(u32, Vec<u8>, Dirent)> {
    if n.len() < DIRENT_HDR || crc(&n[..32]) != rd_u32(n, 32) {
        return None;
    }
    let name = n.get(DIRENT_HDR..DIRENT_HDR + n[28] as usize)?;
    if crc(name) != rd_u32(n, 36) {
        return None;
    }
    let d = Dirent {
        version: rd_u32(n, 16),
        ino: rd_u32(n, 20),
    };
    Some((rd_u32(n, 12), name.to_vec(), d))
}

fn parse_inode(n: &[u8]) -> Result<Option<(u32, InodeNode)>> {
    if n.len() < INODE_HDR || crc(&n[..60]) != rd_u32(n, 64) {
        return Ok(None);
    }
    let Some(raw) = n.get(INODE_HDR..INODE_HDR + rd_u32(n, 48) as usize) else {
        return Ok(None);
    };
    if crc(raw) != rd_u32(n, 60) {
        return Ok(None);
    }
    let (offset, dsize, isize) = (rd_u32(n, 44), rd_u32(n, 52) as usize, rd_u32(n, 28));
    if dsize > PAGE || offset as usize + dsize > MAX_FILE || isize as usize > MAX_FILE {
        bail!("JFFS2 inode node with implausible size");
    }
    let node = InodeNode {
        version: rd_u32(n, 16),
        mode: rd_u32(n, 20),
        uid: rd_u16(n, 24),
        gid: rd_u16(n, 26),
        isize,
        mtime: rd_u32(n, 36),
        offset,
        data: decompress(n[56], raw, dsize)?,
    };
    Ok(Some((rd_u32(n, 12), node)))
}

fn scan(img: &[u8]) -> Result<Log> {
    let mut log = Log::default();
    let mut off = 0;
    while off + 12 <= img.len() {
        let totlen = rd_u32(img, off + 4) as usize;
        if rd_u16(img, off) != MAGIC
            || crc(&img[off..off + 8]) != rd_u32(img, off + 8)
            || totlen < 12
            || totlen > img.len() - off
        {
            off += 4;
            continue;
        }
        let nt = rd_u16(img, off + 2);
        let node = &img[off..off + totlen];
        off += (totlen + 3) & !3;
        if nt & ACCURATE == 0 {
            continue; // obsoleted node
        }
        match nt {
            DIRENT => {
                if let Some((pino, name, d)) = parse_dirent(node) {
                    let key = (pino, name);
                    if log
                        .dirents
                        .get(&key)
                        .is_none_or(|old| d.version > old.version)
                    {
                        log.dirents.insert(key, d);
                    }
                }
            }
            INODE => {
                if let Some((ino, n)) = parse_inode(node)? {
                    log.inodes.entry(ino).or_default().push(n);
                }
            }
            _ if nt & INCOMPAT_OR_ROCOMPAT != 0 => {
                bail!("unsupported JFFS2 node type {nt:#06x} (e.g. xattr)")
            }
            _ => {} // cleanmarker, padding, summary
        }
    }
    Ok(log)
}

/// Apply data nodes in version order; each node's `isize` is the file size after that write.
fn content(nodes: &mut [InodeNode]) -> Vec<u8> {
    nodes.sort_by_key(|n| n.version);
    let mut data = Vec::new();
    for n in nodes.iter() {
        let start = n.offset as usize;
        let end = start + n.data.len();
        if data.len() < end {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(&n.data);
        data.resize(n.isize as usize, 0);
    }
    data
}

fn kind_of(mode: u32) -> Option<char> {
    TYPES.iter().find(|t| mode & S_IFMT == t.1).map(|t| t.0)
}

/// Extract a JFFS2 image into a new directory with `manifest.tsv`.
pub fn extract(img: &[u8], out: &Path) -> Result<usize> {
    if img.is_empty() || !img.len().is_multiple_of(ERASE_SIZE as usize) {
        bail!("JFFS2 image size is not a multiple of the {ERASE_SIZE:#x} erase block size");
    }
    let mut log = scan(img)?;
    let output = host::OutputDir::new(out)?;
    let dir = output.path();
    let mut children: BTreeMap<u32, Vec<(String, u32)>> = BTreeMap::new();
    for ((pino, name), d) in &log.dirents {
        if d.ino != 0 {
            let name = String::from_utf8(name.clone()).context("non-UTF8 JFFS2 filename")?;
            children.entry(*pino).or_default().push((name, d.ino));
        }
    }
    let root = log.inodes.get_mut(&ROOT_INO).map(|n| {
        n.sort_by_key(|n| n.version);
        n.last().map(|n| (n.mode, n.uid, n.gid, n.mtime))
    });
    let (mode, uid, gid, mtime) = root.flatten().unwrap_or((0o755, 0, 0, 0));
    let mut entries = vec![Entry {
        kind: 'd',
        mode: (mode & 0o7777) as u16,
        uid: uid.into(),
        gid: gid.into(),
        mtime,
        md5: String::new(),
        path: ".".into(),
        extra: String::new(),
    }];
    let mut visited = BTreeSet::from([ROOT_INO]);
    let mut stack = vec![(ROOT_INO, String::new())];
    while let Some((dino, prefix)) = stack.pop() {
        for (name, ino) in children.get(&dino).into_iter().flatten() {
            host::safe_name(name)?;
            let path = format!("{prefix}{name}");
            if squash::reserved(&path) {
                bail!("reserved JFFS2 path {path:?}");
            }
            let Some(nodes) = log.inodes.get_mut(ino) else {
                eprintln!("  warning: JFFS2 entry {path:?} has no inode data, skipped");
                continue;
            };
            let data = content(nodes);
            let last = nodes.last().context("JFFS2 inode without nodes")?;
            let kind = kind_of(last.mode).context("unknown JFFS2 file type")?;
            let dst = host::contained_path(dir, &path)?;
            let (md5, extra) = match kind {
                'd' => {
                    if !visited.insert(*ino) {
                        bail!("JFFS2 directory loop at {path:?}");
                    }
                    fs::create_dir(&dst)?;
                    stack.push((*ino, format!("{path}/")));
                    (String::new(), String::new())
                }
                'f' => {
                    host::write_new(&dst, &data)?;
                    (md5_hex(&data), String::new())
                }
                'l' => {
                    let target = String::from_utf8(data).context("non-UTF8 symlink target")?;
                    if target.contains(['\t', '\n', '\r']) {
                        bail!("symlink target cannot be represented in manifest");
                    }
                    (String::new(), target)
                }
                // device numbers are kept as their raw on-flash bytes
                _ => (
                    String::new(),
                    data.iter().map(|b| format!("{b:02x}")).collect(),
                ),
            };
            if kind == 'd' || kind == 'f' {
                host::make_editable(&dst, (last.mode & 0o7777) as u16)?;
            }
            entries.push(Entry {
                kind,
                mode: (last.mode & 0o7777) as u16,
                uid: last.uid.into(),
                gid: last.gid.into(),
                mtime: last.mtime,
                md5,
                path,
                extra,
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let n = entries.len();
    let text = Manifest {
        compressor: TAG.into(),
        block_size: ERASE_SIZE,
        mod_time: 0,
        entries,
    }
    .to_text();
    fs::write(dir.join(MANIFEST), &text)?;
    fs::write(dir.join(ORIGINAL_MANIFEST), &text)?;
    fs::write(
        dir.join(VIRTUAL_SYMLINKS),
        b"Symlinks and special files are stored in manifest.tsv\n",
    )?;
    output.commit()?;
    Ok(n)
}

fn header(node: &mut [u8], nodetype: u16) {
    let len = node.len() as u32;
    node[0..2].copy_from_slice(&MAGIC.to_le_bytes());
    node[2..4].copy_from_slice(&nodetype.to_le_bytes());
    wr_u32(node, 4, len);
    let c = crc(&node[..8]);
    wr_u32(node, 8, c);
}

fn dirent_node(pino: u32, version: u32, ino: u32, mtime: u32, dt: u8, name: &[u8]) -> Vec<u8> {
    let mut n = vec![0u8; DIRENT_HDR + name.len()];
    header(&mut n, DIRENT);
    for (o, v) in [(12, pino), (16, version), (20, ino), (24, mtime)] {
        wr_u32(&mut n, o, v);
    }
    n[28] = name.len() as u8;
    n[29] = dt;
    let c = crc(&n[..32]);
    wr_u32(&mut n, 32, c);
    wr_u32(&mut n, 36, crc(name));
    n[DIRENT_HDR..].copy_from_slice(name);
    n
}

fn inode_node(
    ino: u32,
    version: u32,
    e: &Entry,
    mode: u32,
    isize: usize,
    offset: usize,
    data: &[u8],
) -> Vec<u8> {
    let mut n = vec![0u8; INODE_HDR + data.len()];
    header(&mut n, INODE);
    wr_u32(&mut n, 12, ino);
    wr_u32(&mut n, 16, version);
    wr_u32(&mut n, 20, mode);
    n[24..26].copy_from_slice(&(e.uid as u16).to_le_bytes());
    n[26..28].copy_from_slice(&(e.gid as u16).to_le_bytes());
    for (o, v) in [
        (28, isize as u32),
        (32, e.mtime),
        (36, e.mtime),
        (40, e.mtime),
    ] {
        wr_u32(&mut n, o, v);
    }
    wr_u32(&mut n, 44, offset as u32);
    wr_u32(&mut n, 48, data.len() as u32);
    wr_u32(&mut n, 52, data.len() as u32);
    wr_u32(&mut n, 60, crc(data));
    let c = crc(&n[..60]);
    wr_u32(&mut n, 64, c);
    n[INODE_HDR..].copy_from_slice(data);
    n
}

/// Appends nodes so that none crosses an erase block; every block starts with a cleanmarker.
struct Writer {
    out: Vec<u8>,
    erase: usize,
}

impl Writer {
    fn cleanmarker(&mut self) {
        let mut n = vec![0u8; 12];
        header(&mut n, CLEANMARKER);
        self.out.extend(n);
    }

    fn push(&mut self, node: Vec<u8>) {
        let len = (node.len() + 3) & !3;
        if self.out.len() % self.erase + len > self.erase {
            let next = self.out.len().next_multiple_of(self.erase);
            self.out.resize(next, 0xff);
        }
        if self.out.len().is_multiple_of(self.erase) {
            self.cleanmarker();
        }
        self.out.extend(node);
        self.out.resize(self.out.len().next_multiple_of(4), 0xff);
    }

    fn finish(mut self, size: usize) -> Result<Vec<u8>> {
        if self.out.len() > size {
            bail!(
                "rebuilt JFFS2 image ({} bytes, uncompressed) exceeds the partition ({size} bytes)",
                self.out.len()
            );
        }
        // remaining blocks are left erased, each with a cleanmarker so the kernel treats them
        // as free instead of scheduling an erase
        let mut pos = self.out.len().next_multiple_of(self.erase);
        self.out.resize(pos, 0xff);
        while pos < size {
            self.cleanmarker();
            pos += self.erase;
            self.out.resize(pos, 0xff);
        }
        Ok(self.out)
    }
}

/// Build a `size` byte JFFS2 image from an extracted tree + manifest.
pub fn build(dir: &Path, size: usize) -> Result<Vec<u8>> {
    let m = Manifest::from_text(
        &fs::read_to_string(dir.join(MANIFEST)).context("manifest.tsv missing")?,
    )?;
    if m.compressor != TAG {
        bail!("manifest is not a JFFS2 manifest");
    }
    let erase = m.block_size as usize;
    if size == 0 || !size.is_multiple_of(erase) {
        bail!("partition size {size:#x} is not a multiple of the erase block size {erase:#x}");
    }
    let known: BTreeMap<&str, &Entry> = m.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    // (path, entry, host file) for everything in the tree, then manifest-only special files
    let mut items: Vec<(String, Entry, Option<std::path::PathBuf>)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for ent in fs::read_dir(&d)? {
            let p = ent?.path();
            let r = host::manifest_path(p.strip_prefix(dir)?)?;
            if squash::reserved(&r) {
                continue;
            }
            let md = fs::symlink_metadata(&p)?;
            if md.file_type().is_symlink() {
                bail!("{r}: host symlinks are not supported, add symlinks to manifest.tsv");
            }
            let kind = if md.is_dir() { 'd' } else { 'f' };
            if kind == 'd' {
                stack.push(p.clone());
            }
            let e = match known.get(r.as_str()) {
                Some(e) => Entry {
                    kind,
                    ..(*e).clone()
                },
                None => Entry {
                    kind,
                    mode: host::new_file_mode(&md),
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    md5: String::new(),
                    path: r.clone(),
                    extra: String::new(),
                },
            };
            items.push((r, e, Some(p)));
        }
    }
    for e in m.entries.iter().filter(|e| !matches!(e.kind, 'd' | 'f')) {
        items.push((e.path.clone(), e.clone(), None));
    }
    // parents sort before their children
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut w = Writer {
        out: Vec::with_capacity(size),
        erase,
    };
    let mut inos: BTreeMap<String, u32> = BTreeMap::from([(String::new(), ROOT_INO)]);
    // last version per inode; a directory's dirents share its version space
    let mut versions: BTreeMap<u32, u32> = BTreeMap::new();
    if let Some(root) = known.get(".") {
        let mode = 0o040000 | u32::from(root.mode);
        w.push(inode_node(ROOT_INO, 1, root, mode, 0, 0, &[]));
        versions.insert(ROOT_INO, 1);
    }
    for (path, e, host_file) in items {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
        let pino = *inos
            .get(parent)
            .with_context(|| format!("{path}: parent directory missing"))?;
        let (_, type_bits, dt) = *TYPES
            .iter()
            .find(|t| t.0 == e.kind)
            .context("bad manifest kind")?;
        if e.uid > u16::MAX.into() || e.gid > u16::MAX.into() || name.len() > 255 {
            bail!("{path}: uid/gid above 65535 or name longer than 255 bytes");
        }
        let ino = inos.len() as u32 + 1;
        let mode = type_bits | u32::from(e.mode);
        let data = match (e.kind, host_file) {
            ('f', Some(p)) => fs::read(p)?,
            ('l', _) => e.extra.clone().into_bytes(),
            ('c' | 'b', _) => (0..e.extra.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(e.extra.get(i..i + 2).unwrap_or("x"), 16))
                .collect::<Result<_, _>>()
                .with_context(|| format!("{path}: invalid device bytes"))?,
            _ => Vec::new(),
        };
        let mut version = 0;
        let mut offset = 0;
        loop {
            let chunk = &data[offset..(offset + PAGE).min(data.len())];
            version += 1;
            w.push(inode_node(
                ino,
                version,
                &e,
                mode,
                data.len(),
                offset,
                chunk,
            ));
            offset += chunk.len();
            if offset >= data.len() {
                break;
            }
        }
        versions.insert(ino, version);
        let v = versions.entry(pino).or_insert(0);
        *v += 1;
        w.push(dirent_node(pino, *v, ino, e.mtime, dt, name.as_bytes()));
        inos.insert(path, ino);
    }
    w.finish(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtime_backreferences() {
        assert_eq!(rtime(&[b'a', 0, b'b', 2], 4).unwrap(), b"abab");
        assert!(rtime(b"a", 1).is_err());
    }

    #[test]
    fn cleanmarker_crc_matches_kernel() {
        // hdr_crc of the 12 byte NOR cleanmarker as written by mkfs.jffs2 / the kernel
        let mut n = vec![0u8; 12];
        header(&mut n, CLEANMARKER);
        assert_eq!(rd_u32(&n, 8), 0xe41eb0b1);
    }

    #[test]
    fn rebuild_extract_roundtrip() {
        let base = std::env::temp_dir().join(format!("aw-jffs2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        fs::create_dir_all(src.join("lylink")).unwrap();
        let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(src.join("userConfig.bin"), &big).unwrap();
        fs::write(src.join("lylink/bt.mac"), b"00:11:22").unwrap();
        fs::write(src.join("empty"), b"").unwrap();
        let manifest = "#aw-squash\tjffs2\t65536\t0\n\
            d\t755\t0\t0\t0\t\t\t.\n\
            l\t777\t0\t0\t5\t\tuserConfig.bin\tlink\n\
            c\t644\t0\t0\t6\t\t0103\tnode\n";
        fs::write(src.join(MANIFEST), manifest).unwrap();

        let img = build(&src, 0x80000).unwrap();
        assert_eq!(img.len(), 0x80000);
        let out = base.join("out");
        assert_eq!(extract(&img, &out).unwrap(), 7);
        assert_eq!(fs::read(out.join("userConfig.bin")).unwrap(), big);
        assert_eq!(fs::read(out.join("lylink/bt.mac")).unwrap(), b"00:11:22");
        assert_eq!(fs::read(out.join("empty")).unwrap(), b"");
        let text = fs::read_to_string(out.join(MANIFEST)).unwrap();
        assert!(text.contains("l\t777\t0\t0\t5\t\tuserConfig.bin\tlink\n"));
        assert!(text.contains("c\t644\t0\t0\t6\t\t0103\tnode\n"));
        assert!(!squash::tree_modified(&out).unwrap());
        fs::write(out.join("empty"), b"x").unwrap();
        assert!(squash::tree_modified(&out).unwrap());

        // a deletion dirent with a higher version hides the name
        let mut w = Writer {
            out: img[..0x10000].to_vec(),
            erase: 0x10000,
        };
        w.out
            .truncate(w.out.iter().rposition(|&b| b != 0xff).unwrap() + 1);
        w.out.resize(w.out.len().next_multiple_of(4), 0xff);
        w.push(dirent_node(ROOT_INO, 100, 0, 0, 0, b"empty"));
        let out2 = base.join("out2");
        extract(&w.finish(0x10000).unwrap(), &out2).unwrap();
        assert!(!out2.join("empty").exists());
        fs::remove_dir_all(base).unwrap();
    }
}
