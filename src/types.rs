use std::collections::HashSet;
use std::path::PathBuf;

/// Information about a single file on disk.
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub path: PathBuf,
    pub size: u64,
    pub inode: u64,
    pub device: u64,
    /// Number of hard links (names) the file has.
    pub nlink: u64,
    /// Modification time (seconds, nanoseconds) when scanned — re-checked before
    /// the file is touched, so a file changed since the scan is left alone.
    pub mtime: (i64, i64),
    /// Physical location of the file's first and last byte on disk, when APFS
    /// reports it. Two files with the same location already share their blocks
    /// (they are clones), so cloning one onto the other frees nothing.
    pub blocks: Option<(i64, i64)>,
}

/// A group of files that have identical content.
#[derive(Debug, Clone)]
pub struct FileGroup {
    pub size: u64,
    /// files[0] is treated as the "source"; the rest are "targets".
    pub files: Vec<FileInfo>,
    /// Whether this group is selected for reclamation.
    pub selected: bool,
}

impl FileGroup {
    /// True if `files[i]` already shares its blocks with the source (files[0]).
    pub fn is_clone_of_source(&self, i: usize) -> bool {
        i > 0 && self.files[i].blocks.is_some() && self.files[i].blocks == self.files[0].blocks
    }

    /// Bytes saved by converting all targets to clones of the source.
    ///
    /// Targets that are already clones of the source free nothing; targets that
    /// are clones of each other (but not of the source) hold one copy between
    /// them, so they free that one copy.
    pub fn savings(&self) -> u64 {
        let mut seen = HashSet::new();
        let copies = (1..self.files.len())
            .filter(|&i| !self.is_clone_of_source(i))
            .filter(|&i| match self.files[i].blocks {
                Some(b) => seen.insert(b),
                None => true,
            })
            .count();
        self.size.saturating_mul(copies as u64)
    }

    /// Targets that cloning would actually change (not already clones of the source).
    pub fn pending_targets(&self) -> usize {
        (1..self.files.len()).filter(|&i| !self.is_clone_of_source(i)).count()
    }
}

// ---------------------------------------------------------------------------
// Scanner → UI message types
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ScanMessage {
    Phase(ScanPhase),
    /// (done, total) — total == 0 means unknown
    Progress { done: u64, total: u64 },
    Done(Vec<FileGroup>),
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScanPhase {
    Walking,
    Grouping,
    PrefixHashing,
    FullHashing,
}

impl ScanPhase {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Walking => "Scanning files",
            Self::Grouping => "Grouping by size",
            Self::PrefixHashing => "Quick-hashing candidates",
            Self::FullHashing => "Computing full checksums",
        }
    }
}

// ---------------------------------------------------------------------------
// Reclaimer → UI message types
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ReclaimMessage {
    Progress { done: u64, total: u64, reclaimed: u64 },
    Done { total_reclaimed: u64 },
    Error(String),
}
