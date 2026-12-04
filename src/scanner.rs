use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use blake3::Hasher;
use crossbeam_channel::Sender;
use rayon::prelude::*;
use walkdir::WalkDir;

use crate::types::{FileGroup, FileInfo, ScanMessage, ScanPhase};

const READ_BUF: usize = 65_536; // 64 KB: read buffer, and each end read by the quick hash
const QUICK_MAX: u64 = 1 << 20; // files up to 1 MB skip the quick hash

pub fn scan(paths: Vec<PathBuf>, min_size: u64, scan_library: bool, tx: Sender<ScanMessage>) {
    if let Err(e) = scan_inner(paths, min_size, scan_library, &tx) {
        tx.send(ScanMessage::Error(e.to_string())).ok();
    }
}

fn scan_inner(
    paths: Vec<PathBuf>,
    min_size: u64,
    scan_library: bool,
    tx: &Sender<ScanMessage>,
) -> anyhow::Result<()> {
    // ── Phase 1: Walk ─────────────────────────────────────────────────────────
    tx.send(ScanMessage::Phase(ScanPhase::Walking)).ok();

    let mut all_files: Vec<FileInfo> = Vec::new();
    let mut walked = 0u64;

    for root in &paths {
        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_excluded(e, scan_library))
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };

            let size = meta.len();
            if size < min_size {
                continue;
            }

            // Skip locked / immutable files — clonefile can't safely replace them.
            // UF_IMMUTABLE = 0x0002, SF_IMMUTABLE = 0x00020000
            let flags = bsd_flags(entry.path());
            if flags & 0x0002 != 0 || flags & 0x0002_0000 != 0 {
                continue;
            }

            all_files.push(FileInfo {
                path: entry.path().to_path_buf(),
                size,
                inode: meta.ino(),
                device: meta.dev(),
                nlink: meta.nlink(),
                mtime: (meta.mtime(), meta.mtime_nsec()),
                blocks: None,
            });

            walked += 1;
            if walked % 200 == 0 {
                tx.send(ScanMessage::Progress { done: walked, total: 0 }).ok();
            }
        }
    }
    tx.send(ScanMessage::Progress {
        done: all_files.len() as u64,
        total: all_files.len() as u64,
    })
    .ok();

    // ── Phase 2: Group by volume and size ────────────────────────────────────
    // Only files of the same size can be copies, and APFS clones only work
    // within one volume, so files on different volumes are never grouped.
    tx.send(ScanMessage::Phase(ScanPhase::Grouping)).ok();

    let candidates = regroup(all_files.into_iter().map(|f| ((f.device, f.size), f)));

    // Up to 1 MB a file is hashed in full straight away — one read. Bigger files
    // first get a quick hash of their first and last 64 KB, and are read in
    // full only if that matches another file's quick hash.
    let (mut to_hash, large): (Vec<FileInfo>, Vec<FileInfo>) =
        candidates.into_iter().partition(|f| f.size <= QUICK_MAX);

    // ── Phase 3: Quick hash (first + last 64 KB) of big files ────────────────
    tx.send(ScanMessage::Phase(ScanPhase::PrefixHashing)).ok();

    let quick_total = large.len() as u64;
    let quick_done = AtomicU64::new(0);
    let quick_hashed: Vec<(FileInfo, [u8; 32])> = large
        .into_par_iter()
        .filter_map(|file| {
            let h = hash_quick(&file.path, file.size)?;
            let done = quick_done.fetch_add(1, Ordering::Relaxed) + 1;
            if done % 100 == 0 {
                tx.send(ScanMessage::Progress { done, total: quick_total }).ok();
            }
            Some((file, h))
        })
        .collect();

    to_hash.extend(regroup(
        quick_hashed.into_iter().map(|(f, h)| ((f.device, f.size, h), f)),
    ));

    if to_hash.is_empty() {
        tx.send(ScanMessage::Done(vec![])).ok();
        return Ok(());
    }

    // ── Phase 4: Full hash — remaining candidates fully in parallel ───────────
    tx.send(ScanMessage::Phase(ScanPhase::FullHashing)).ok();

    let full_total = to_hash.len() as u64;
    let full_done = AtomicU64::new(0);
    let full_hashed: Vec<(FileInfo, [u8; 32])> = to_hash
        .into_par_iter()
        .filter_map(|file| {
            let h = hash_full(&file.path)?;
            let done = full_done.fetch_add(1, Ordering::Relaxed) + 1;
            if done % 20 == 0 {
                tx.send(ScanMessage::Progress { done, total: full_total }).ok();
            }
            Some((file, h))
        })
        .collect();

    // Regroup by (volume, size, full_hash) — the definitive duplicate sets.
    let mut by_full: HashMap<(u64, u64, [u8; 32]), Vec<FileInfo>> = HashMap::new();
    for (file, hash) in full_hashed {
        by_full.entry((file.device, file.size, hash)).or_default().push(file);
    }

    let mut groups: Vec<FileGroup> = by_full
        .into_values()
        .collect::<Vec<_>>()
        .into_par_iter()
        .filter_map(build_group)
        .collect();

    groups.sort_by(|a, b| b.savings().cmp(&a.savings()));

    tx.send(ScanMessage::Done(groups)).ok();
    Ok(())
}

/// Group files by `key` and keep only groups holding two or more distinct
/// files (hard links to one file are one file), flattened back into one list
/// so rayon can schedule every file independently.
fn regroup<K: std::hash::Hash + Eq>(files: impl Iterator<Item = (K, FileInfo)>) -> Vec<FileInfo> {
    let mut groups: HashMap<K, Vec<FileInfo>> = HashMap::new();
    for (k, f) in files {
        groups.entry(k).or_default().push(f);
    }
    groups
        .into_values()
        .filter(|g| !all_same_inode(g))
        .flatten()
        .collect()
}

/// Turn one set of identical files into a reclaimable group, or None if
/// cloning would free nothing.
///
/// - Several names of one file (hard links) count once.
/// - The source is the file most of the others already share blocks with, so
///   copies cloned on an earlier run are left as they are.
/// - A hard-linked target is left alone: cloning one of its names would break
///   the link and free nothing while the other names keep the old data.
/// - Targets already sharing the source's blocks free nothing and are skipped.
fn build_group(mut files: Vec<FileInfo>) -> Option<FileGroup> {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut seen = HashSet::new();
    files.retain(|f| seen.insert((f.device, f.inode)));
    if files.len() < 2 {
        return None;
    }

    for f in files.iter_mut() {
        f.blocks = physical_blocks(&f.path, f.size);
    }

    let mut sharing: HashMap<(i64, i64), usize> = HashMap::new();
    for b in files.iter().filter_map(|f| f.blocks) {
        *sharing.entry(b).or_default() += 1;
    }
    let shared = |f: &FileInfo| f.blocks.map_or(1, |b| sharing[&b]);
    // max_by_key keeps the last maximum, so search in reverse to prefer the
    // first path among equals.
    let src = (0..files.len())
        .rev()
        .max_by_key(|&i| (shared(&files[i]), files[i].nlink > 1))?;
    let source = files.remove(src);

    files.retain(|f| f.nlink == 1);
    files.insert(0, source);

    let group = FileGroup { size: files[0].size, files, selected: true };
    (group.savings() > 0).then_some(group)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Read BSD file flags (st_flags) via lstat — returns 0 on any error.
fn bsd_flags(path: &Path) -> u32 {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return 0;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(cpath.as_ptr(), &mut st) } == 0 {
        st.st_flags
    } else {
        0
    }
}

fn all_same_inode(files: &[FileInfo]) -> bool {
    let first = (files[0].inode, files[0].device);
    files.iter().all(|f| (f.inode, f.device) == first)
}

/// Hash of the size and the first and last 64 KB. Files that differ here can't
/// be copies; only files whose quick hashes match are read in full. Reading
/// both ends tells apart files that share a header (videos, disk images,
/// documents from one template) far better than the start alone.
fn hash_quick(path: &Path, size: u64) -> Option<[u8; 32]> {
    let mut file = File::open(path).ok()?;
    let mut h = Hasher::new();
    h.update(&size.to_le_bytes());
    let mut buf = vec![0u8; READ_BUF];
    for start in [0, size.saturating_sub(READ_BUF as u64)] {
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut filled = 0;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return None,
            }
        }
        h.update(&buf[..filled]);
    }
    Some(*h.finalize().as_bytes())
}

/// Physical disk offsets of a file's first and last byte (`F_LOG2PHYS_EXT`).
/// APFS clones share blocks, so clones of one another report the same
/// offsets while independent copies don't. None when it can't be told (not
/// APFS, a compressed file, …), in which case the file counts as a copy.
pub(crate) fn physical_blocks(path: &Path, size: u64) -> Option<(i64, i64)> {
    if size == 0 {
        return None;
    }
    let file = File::open(path).ok()?;
    let at = |offset: u64| -> Option<i64> {
        let mut l2p = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: 1,
            l2p_devoffset: offset as libc::off_t,
        };
        // SAFETY: l2p is a valid log2phys the kernel reads and fills in.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut l2p) };
        (r == 0).then_some(l2p.l2p_devoffset)
    };
    Some((at(0)?, at(size - 1)?))
}

fn hash_full(path: &Path) -> Option<[u8; 32]> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut h = Hasher::new();
    let mut buf = vec![0u8; READ_BUF];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                h.update(&buf[..n]);
            }
            Err(_) => return None,
        }
    }
    Some(*h.finalize().as_bytes())
}

/// Returns true if walkdir should not descend into (or yield) this entry.
fn is_excluded(entry: &walkdir::DirEntry, scan_library: bool) -> bool {
    let path = entry.path();

    let name = match path.file_name() {
        Some(n) => n.to_string_lossy(),
        None => return false,
    };
    let name = name.as_ref();

    if entry.file_type().is_dir() && is_package_dir(name) {
        return true;
    }

    if path.parent().map_or(false, |p| p == Path::new("/")) {
        if matches!(name, "System" | "dev" | "private" | "cores" | "proc") {
            return true;
        }
    }

    if !scan_library && is_library_dir(path) {
        return true;
    }

    false
}

/// macOS package bundle extensions — directories Finder displays as single files.
fn is_package_dir(name: &str) -> bool {
    const PKGS: &[&str] = &[
        ".app",
        ".bundle",
        ".framework",
        ".plugin",
        ".kext",
        ".photoslibrary",
        ".imovielibrary",
        ".aplibrary",
        ".rtfd",
        ".xcodeproj",
        ".xcworkspace",
        ".playground",
        ".pages",
        ".numbers",
        ".key",
        ".sparsebundle",
    ];
    PKGS.iter().any(|ext| name.ends_with(ext))
}

/// Returns true if `path` is a Library directory that should be skipped by default.
fn is_library_dir(path: &Path) -> bool {
    if let Ok(home) = std::env::var("HOME") {
        if path == Path::new(&home).join("Library") {
            return true;
        }
    }
    if path.parent() == Some(Path::new("/"))
        && path.file_name().map_or(false, |n| n == "Library")
    {
        return true;
    }
    false
}
