use super::{
    block_cache_sync_all, get_block_cache, BlockDevice, DirEntry, DiskInode, DiskInodeType,
    EasyFileSystem, DIRENT_SZ,
};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::{Mutex, MutexGuard};
/// Virtual filesystem layer over easy-fs
pub struct Inode {
    /// Slot of this inode in the filesystem inode table.
    ///
    /// Stored up front instead of being derived from `block_id` on demand:
    /// deriving it needs the inode area start from the filesystem, whose mutex
    /// is already held by callers such as `link` and `unlink`, and the spin
    /// mutex is not reentrant.
    inode_id: u32,
    block_id: usize,
    block_offset: usize,
    fs: Arc<Mutex<EasyFileSystem>>,
    block_device: Arc<dyn BlockDevice>,
}

impl Inode {
    /// Create a vfs inode
    pub fn new(
        block_id: u32,
        block_offset: usize,
        fs: Arc<Mutex<EasyFileSystem>>,
        block_device: Arc<dyn BlockDevice>,
        inode_id: u32,
    ) -> Self {
        Self {
            inode_id,
            block_id: block_id as usize,
            block_offset,
            fs,
            block_device,
        }
    }
    /// Call a function over a disk inode to read it
    fn read_disk_inode<V>(&self, f: impl FnOnce(&DiskInode) -> V) -> V {
        get_block_cache(self.block_id, Arc::clone(&self.block_device))
            .lock()
            .read(self.block_offset, f)
    }
    /// Call a function over a disk inode to modify it
    fn modify_disk_inode<V>(&self, f: impl FnOnce(&mut DiskInode) -> V) -> V {
        get_block_cache(self.block_id, Arc::clone(&self.block_device))
            .lock()
            .modify(self.block_offset, f)
    }
    /// Find inode under a disk inode by name
    fn find_inode_id(&self, name: &str, disk_inode: &DiskInode) -> Option<u32> {
        // assert it is a directory
        assert!(disk_inode.is_dir());
        let file_count = (disk_inode.size as usize) / DIRENT_SZ;
        let mut dirent = DirEntry::empty();
        for i in 0..file_count {
            assert_eq!(
                disk_inode.read_at(DIRENT_SZ * i, dirent.as_bytes_mut(), &self.block_device,),
                DIRENT_SZ,
            );
            if dirent.name() == name {
                return Some(dirent.inode_id() as u32);
            }
        }
        None
    }
    /// Find inode under current inode by name
    pub fn find(&self, name: &str) -> Option<Arc<Inode>> {
        let fs = self.fs.lock();
        self.read_disk_inode(|disk_inode| {
            self.find_inode_id(name, disk_inode).map(|inode_id| {
                let (block_id, block_offset) = fs.get_disk_inode_pos(inode_id);
                Arc::new(Self::new(
                    block_id,
                    block_offset,
                    self.fs.clone(),
                    self.block_device.clone(),
                    inode_id,
                ))
            })
        })
    }
    /// Increase the size of a disk inode
    fn increase_size(
        &self,
        new_size: u32,
        disk_inode: &mut DiskInode,
        fs: &mut MutexGuard<EasyFileSystem>,
    ) {
        if new_size < disk_inode.size {
            return;
        }
        let blocks_needed = disk_inode.blocks_num_needed(new_size);
        let mut v: Vec<u32> = Vec::new();
        for _ in 0..blocks_needed {
            v.push(fs.alloc_data());
        }
        disk_inode.increase_size(new_size, v, &self.block_device);
    }
    /// Create inode under current inode by name
    pub fn create(&self, name: &str) -> Option<Arc<Inode>> {
        let mut fs = self.fs.lock();
        let op = |root_inode: &DiskInode| {
            // assert it is a directory
            assert!(root_inode.is_dir());
            // has the file been created?
            self.find_inode_id(name, root_inode)
        };
        if self.read_disk_inode(op).is_some() {
            return None;
        }
        // create a new file
        // alloc a inode with an indirect block
        let new_inode_id = fs.alloc_inode();
        // initialize inode
        let (new_inode_block_id, new_inode_block_offset) = fs.get_disk_inode_pos(new_inode_id);
        get_block_cache(new_inode_block_id as usize, Arc::clone(&self.block_device))
            .lock()
            .modify(new_inode_block_offset, |new_inode: &mut DiskInode| {
                new_inode.initialize(DiskInodeType::File);
            });
        self.modify_disk_inode(|root_inode| {
            // append file in the dirent
            let file_count = (root_inode.size as usize) / DIRENT_SZ;
            let new_size = (file_count + 1) * DIRENT_SZ;
            // increase size
            self.increase_size(new_size as u32, root_inode, &mut fs);
            // write dirent
            let dirent = DirEntry::new(name, new_inode_id);
            root_inode.write_at(
                file_count * DIRENT_SZ,
                dirent.as_bytes(),
                &self.block_device,
            );
        });

        let (block_id, block_offset) = fs.get_disk_inode_pos(new_inode_id);
        block_cache_sync_all();
        // return inode
        Some(Arc::new(Self::new(
            block_id,
            block_offset,
            self.fs.clone(),
            self.block_device.clone(),
            new_inode_id,
        )))
        // release efs lock automatically by compiler
    }
    /// List inodes under current inode
    pub fn ls(&self) -> Vec<String> {
        let _fs = self.fs.lock();
        self.read_disk_inode(|disk_inode| {
            let file_count = (disk_inode.size as usize) / DIRENT_SZ;
            let mut v: Vec<String> = Vec::new();
            for i in 0..file_count {
                let mut dirent = DirEntry::empty();
                assert_eq!(
                    disk_inode.read_at(i * DIRENT_SZ, dirent.as_bytes_mut(), &self.block_device,),
                    DIRENT_SZ,
                );
                v.push(String::from(dirent.name()));
            }
            v
        })
    }
    /// Read data from current inode
    pub fn read_at(&self, offset: usize, buf: &mut [u8]) -> usize {
        let _fs = self.fs.lock();
        self.read_disk_inode(|disk_inode| disk_inode.read_at(offset, buf, &self.block_device))
    }
    /// Write data to current inode
    pub fn write_at(&self, offset: usize, buf: &[u8]) -> usize {
        let mut fs = self.fs.lock();
        let size = self.modify_disk_inode(|disk_inode| {
            self.increase_size((offset + buf.len()) as u32, disk_inode, &mut fs);
            disk_inode.write_at(offset, buf, &self.block_device)
        });
        block_cache_sync_all();
        size
    }
    /// Clear the data in current inode
    pub fn clear(&self) {
        let mut fs = self.fs.lock();
        self.modify_disk_inode(|disk_inode| {
            let size = disk_inode.size;
            let data_blocks_dealloc = disk_inode.clear_size(&self.block_device);
            assert!(data_blocks_dealloc.len() == DiskInode::total_blocks(size) as usize);
            for data_block in data_blocks_dealloc.into_iter() {
                fs.dealloc_data(data_block);
            }
        });
        block_cache_sync_all();
    }

    /// Number of hard links pointing at this inode.
    pub fn nlink(&self) -> u32 {
        self.read_disk_inode(|disk_inode| disk_inode.nlink)
    }

    /// Id of this inode in the filesystem inode table.
    pub fn inode_id(&self) -> u32 {
        self.inode_id
    }

    /// Whether this inode is a directory.
    pub fn is_dir(&self) -> bool {
        self.read_disk_inode(|disk_inode| disk_inode.is_dir())
    }

    /// Create a hard link `name` under the directory `self` pointing at `src`.
    ///
    /// Returns `false` when `name` already exists. The target inode's `nlink` is
    /// increased, so the data stays alive until every name is removed.
    pub fn link(&self, name: &str, src: &Arc<Inode>) -> bool {
        let mut fs = self.fs.lock();
        let op = |dir_inode: &DiskInode| {
            assert!(dir_inode.is_dir());
            self.find_inode_id(name, dir_inode)
        };
        if self.read_disk_inode(op).is_some() {
            return false;
        }
        let src_inode_id = src.inode_id();
        // bump the link count of the target inode
        src.modify_disk_inode(|disk_inode| disk_inode.increase_nlink());
        self.modify_disk_inode(|dir_inode| {
            let file_count = (dir_inode.size as usize) / DIRENT_SZ;
            let new_size = (file_count + 1) * DIRENT_SZ;
            self.increase_size(new_size as u32, dir_inode, &mut fs);
            let dirent = DirEntry::new(name, src_inode_id);
            dir_inode.write_at(
                file_count * DIRENT_SZ,
                dirent.as_bytes(),
                &self.block_device,
            );
        });
        block_cache_sync_all();
        true
    }

    /// Remove the directory entry `name` under the directory `self`.
    ///
    /// When this was the last name of the inode, its data blocks and the inode
    /// slot itself are released. Returns `false` when `name` does not exist.
    ///
    /// The block cache is guarded by a non-reentrant spin mutex, so every
    /// `get_block_cache(..).lock()` section is kept short and never nests
    /// another acquisition on the same block: the data blocks to release are
    /// collected first and only freed after the cache guard is dropped.
    pub fn unlink(&self, name: &str) -> bool {
        let mut fs = self.fs.lock();
        // locate the entry and the inode it points at
        let found = self.read_disk_inode(|dir_inode| {
            assert!(dir_inode.is_dir());
            let file_count = (dir_inode.size as usize) / DIRENT_SZ;
            let mut dirent = DirEntry::empty();
            for i in 0..file_count {
                assert_eq!(
                    dir_inode.read_at(DIRENT_SZ * i, dirent.as_bytes_mut(), &self.block_device),
                    DIRENT_SZ,
                );
                if dirent.name() == name {
                    return Some((i, file_count, dirent.inode_id() as u32));
                }
            }
            None
        });
        let Some((idx, file_count, victim_id)) = found else {
            return false;
        };
        // drop one link
        let (victim_block_id, victim_offset) = fs.get_disk_inode_pos(victim_id);
        let remaining = get_block_cache(victim_block_id as usize, Arc::clone(&self.block_device))
            .lock()
            .modify(victim_offset, |disk_inode: &mut DiskInode| {
                disk_inode.decrease_nlink()
            });
        // only when no name is left do we free the payload
        let mut released = Vec::new();
        if remaining == 0 {
            released = get_block_cache(victim_block_id as usize, Arc::clone(&self.block_device))
                .lock()
                .modify(victim_offset, |disk_inode: &mut DiskInode| {
                    let size = disk_inode.size;
                    let blocks = disk_inode.clear_size(&self.block_device);
                    assert_eq!(blocks.len(), DiskInode::total_blocks(size) as usize);
                    blocks
                });
            fs.dealloc_inode(victim_id);
        }
        // release the payload outside the inode cache guard
        for block in released {
            fs.dealloc_data(block);
        }
        // compact the directory: move the last entry into the hole we just made
        let last: Option<[u8; DIRENT_SZ]> = self.read_disk_inode(|dir_inode| {
            if idx + 1 != file_count {
                let mut entry = DirEntry::empty();
                assert_eq!(
                    dir_inode.read_at(
                        (file_count - 1) * DIRENT_SZ,
                        entry.as_bytes_mut(),
                        &self.block_device
                    ),
                    DIRENT_SZ,
                );
                let mut bytes = [0u8; DIRENT_SZ];
                bytes.copy_from_slice(entry.as_bytes());
                Some(bytes)
            } else {
                None
            }
        });
        self.modify_disk_inode(|dir_inode| {
            if let Some(bytes) = last {
                dir_inode.write_at(idx * DIRENT_SZ, &bytes, &self.block_device);
            }
            // zero the now unused trailing entry and shrink the size
            let mut empty = DirEntry::empty();
            dir_inode.write_at(
                (file_count - 1) * DIRENT_SZ,
                empty.as_bytes_mut(),
                &self.block_device,
            );
            dir_inode.size -= DIRENT_SZ as u32;
        });
        block_cache_sync_all();
        true
    }
}
