//! Read-only FUSE filesystem exposing the catalog as ordinary video files.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, Request,
};
use tracing::warn;

use crate::catalog::FileEntry;
use crate::reader::Reader;

const TTL: Duration = Duration::from_secs(10);
const ROOT: u64 = 1;

enum NodeKind {
    Dir(BTreeMap<OsString, u64>),
    File(Arc<FileEntry>),
}

struct Node {
    parent: u64,
    mtime: SystemTime,
    kind: NodeKind,
}

#[derive(Default)]
pub struct Tree {
    nodes: HashMap<u64, Node>,
    total_bytes: u64,
}

/// Keeps inode numbers stable across rebuilds, so Plex and the kernel see the
/// same file as the same file. A file's inode is keyed by path and size: if the
/// stream behind a path changes size it becomes a new file, which drops any
/// page cache the kernel kept for the old one.
#[derive(Default)]
struct Inodes {
    map: HashMap<(PathBuf, u64), u64>,
    next: u64,
}

impl Inodes {
    fn get(&mut self, path: &Path, size: u64) -> u64 {
        if self.next == 0 {
            self.next = ROOT + 1;
        }
        *self
            .map
            .entry((path.to_path_buf(), size))
            .or_insert_with(|| {
                self.next += 1;
                self.next - 1
            })
    }
}

/// Owned by the refresher: publishes new trees to a mounted [`Vfs`].
pub struct Shared {
    tree: RwLock<Arc<Tree>>,
    inodes: Mutex<Inodes>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tree: RwLock::new(Arc::new(Tree::default())),
            inodes: Mutex::default(),
        })
    }

    fn tree(&self) -> Arc<Tree> {
        self.tree.read().unwrap().clone()
    }

    /// Replace what the filesystem shows. Returns true if the set of files changed.
    pub fn publish(&self, files: &[(PathBuf, Arc<FileEntry>)]) -> bool {
        let mut inodes = self.inodes.lock().unwrap();
        let epoch = UNIX_EPOCH;
        let mut nodes: HashMap<u64, Node> = HashMap::new();
        nodes.insert(
            ROOT,
            Node {
                parent: ROOT,
                mtime: epoch,
                kind: NodeKind::Dir(BTreeMap::new()),
            },
        );
        let mut total = 0;

        for (path, entry) in files {
            total += entry.size;
            let mut parent = ROOT;
            let mut so_far = PathBuf::new();
            let comps: Vec<_> = path
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_os_string()),
                    _ => None,
                })
                .collect();
            for (i, name) in comps.iter().enumerate() {
                so_far.push(name);
                let is_file = i + 1 == comps.len();
                let ino = inodes.get(&so_far, if is_file { entry.size } else { u64::MAX });
                if let Some(Node {
                    kind: NodeKind::Dir(children),
                    ..
                }) = nodes.get_mut(&parent)
                {
                    children.insert(name.clone(), ino);
                }
                let node = nodes.entry(ino).or_insert_with(|| Node {
                    parent,
                    mtime: epoch,
                    kind: if is_file {
                        NodeKind::File(entry.clone())
                    } else {
                        NodeKind::Dir(BTreeMap::new())
                    },
                });
                node.mtime = node.mtime.max(entry.mtime);
                parent = ino;
            }
        }
        // Directories carry the newest mtime below them, so Plex's scanner notices new files.
        let root_mtime = nodes.values().map(|n| n.mtime).max().unwrap_or(epoch);
        nodes.get_mut(&ROOT).unwrap().mtime = root_mtime;

        let new = Arc::new(Tree {
            nodes,
            total_bytes: total,
        });
        let mut cur = self.tree.write().unwrap();
        let changed = file_set(&cur) != file_set(&new);
        *cur = new;
        changed
    }
}

fn file_set(t: &Tree) -> Vec<u64> {
    let mut v: Vec<u64> = t
        .nodes
        .iter()
        .filter(|(_, n)| matches!(n.kind, NodeKind::File(_)))
        .map(|(i, _)| *i)
        .collect();
    v.sort_unstable();
    v
}

pub struct Vfs {
    shared: Arc<Shared>,
    reader: Arc<Reader>,
    rt: tokio::runtime::Handle,
    handles: Mutex<HashMap<u64, Arc<FileEntry>>>,
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
}

impl Vfs {
    pub fn new(shared: Arc<Shared>, reader: Arc<Reader>, rt: tokio::runtime::Handle) -> Self {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Self {
            shared,
            reader,
            rt,
            handles: Mutex::default(),
            next_fh: AtomicU64::new(1),
            uid,
            gid,
        }
    }

    fn attr(&self, ino: u64, node: &Node) -> FileAttr {
        let (kind, size, perm, nlink) = match &node.kind {
            NodeKind::Dir(_) => (FileType::Directory, 0, 0o555, 2),
            NodeKind::File(f) => (FileType::RegularFile, f.size, 0o444, 1),
        };
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: node.mtime,
            mtime: node.mtime,
            ctime: node.mtime,
            crtime: node.mtime,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 128 * 1024,
            flags: 0,
        }
    }
}

impl Filesystem for Vfs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let tree = self.shared.tree();
        let found = match tree.nodes.get(&parent.0) {
            Some(Node {
                kind: NodeKind::Dir(children),
                ..
            }) => children.get(name).copied(),
            Some(_) => return reply.error(Errno::ENOTDIR),
            None => None,
        };
        match found.and_then(|ino| tree.nodes.get(&ino).map(|n| (ino, n))) {
            Some((ino, node)) => reply.entry(&TTL, &self.attr(ino, node), Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let tree = self.shared.tree();
        match tree.nodes.get(&ino.0) {
            Some(node) => reply.attr(&TTL, &self.attr(ino.0, node)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let tree = self.shared.tree();
        let Some(node) = tree.nodes.get(&ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        let NodeKind::Dir(children) = &node.kind else {
            return reply.error(Errno::ENOTDIR);
        };
        let dots = [
            (ino.0, FileType::Directory, OsStr::new(".")),
            (node.parent, FileType::Directory, OsStr::new("..")),
        ];
        let kids = children.iter().map(|(name, &child)| {
            let kind = match tree.nodes.get(&child).map(|n| &n.kind) {
                Some(NodeKind::File(_)) => FileType::RegularFile,
                _ => FileType::Directory,
            };
            (child, kind, name.as_os_str())
        });
        for (i, (child, kind, name)) in dots
            .into_iter()
            .chain(kids)
            .enumerate()
            .skip(offset as usize)
        {
            if reply.add(INodeNo(child), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let tree = self.shared.tree();
        match tree.nodes.get(&ino.0).map(|n| &n.kind) {
            Some(NodeKind::File(f)) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                self.handles.lock().unwrap().insert(fh, f.clone());
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
            Some(NodeKind::Dir(_)) => reply.error(Errno::EISDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(entry) = self.handles.lock().unwrap().get(&fh.0).cloned() else {
            return reply.error(Errno::EIO);
        };
        // Answer from a tokio task so one slow request doesn't hold up the session.
        let reader = self.reader.clone();
        self.rt.spawn(async move {
            match reader.read(&entry, offset, size).await {
                Ok(data) => reply.data(&data),
                Err(e) => {
                    warn!("read {} @{offset}+{size}: {e:#}", entry.url);
                    reply.error(Errno::EIO);
                }
            }
        });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.handles.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let tree = self.shared.tree();
        let bsize = 4096u32;
        let blocks = tree.total_bytes.div_ceil(u64::from(bsize));
        reply.statfs(blocks, 0, 0, tree.nodes.len() as u64, 0, bsize, 255, bsize);
    }
}
