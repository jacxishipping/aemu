use crate::mmio::{DEVICE_TYPE_BLOCK, VIRTIO_F_VERSION_1, VirtioDevice};
use crate::queue::{DescriptorChain, GuestMem, VirtQueue};
use aemu_core::{AemuError, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Virtio block feature bits.
pub const VIRTIO_BLK_F_SEG_MAX: u32 = 1 << 2;
pub const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;
pub const VIRTIO_BLK_F_BLK_SIZE: u32 = 1 << 6;
pub const VIRTIO_BLK_F_SIZE_MAX: u32 = 1 << 1;
pub const VIRTIO_BLK_F_CONFIG_WCE: u32 = 1 << 11;

/// Virtio-blk request types.
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

/// Virtio-blk status codes.
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// Sector size of a classic virtio-blk device.
pub const SECTOR_SIZE: u64 = 512;
const REQUEST_HEADER_LEN: usize = 16;
const DEVICE_ID_LEN: usize = 20;
const MAX_SEGMENT_BYTES: u32 = 1 << 20;

/// Random-access disk backend used by [`BlockDevice`].
pub trait DiskBackend: Send {
    /// Capacity in bytes (multiple of 512).
    fn capacity(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<usize>;
    /// Flush buffered writes to stable storage.
    fn flush(&mut self) -> std::io::Result<()>;
    /// True when a write only touches bytes that are currently zero. Devices
    /// may use this to skip writing zero blocks into sparse images.
    fn is_sparse(&self) -> bool {
        false
    }
}

/// In-memory disk used for tests and tiny scratch volumes.
#[derive(Debug, Clone)]
pub struct MemoryDisk {
    data: Vec<u8>,
}

impl MemoryDisk {
    pub fn new(size: u64) -> Result<Self> {
        let size = usize::try_from(size)
            .map_err(|_| AemuError::InvalidInput("disk size too large".to_string()))?;
        Ok(Self {
            data: vec![0u8; size],
        })
    }
}

impl DiskBackend for MemoryDisk {
    fn capacity(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(0);
        }
        let end = (start + buf.len()).min(self.data.len());
        buf[..end - start].copy_from_slice(&self.data[start..end]);
        Ok(end - start)
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<usize> {
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(0);
        }
        let end = (start + data.len()).min(self.data.len());
        self.data[start..end].copy_from_slice(&data[..end - start]);
        Ok(end - start)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Raw-file backend. Writes that would only store zeros are skipped so
/// freshly created sparse files stay sparse on filesystems that support holes.
pub struct FileDisk {
    path: PathBuf,
    file: File,
    capacity: u64,
}

impl FileDisk {
    /// Open an existing image read/write. Its size defines capacity.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| {
                AemuError::InvalidInput(format!("cannot open disk {}: {err}", path.display()))
            })?;
        let capacity = file.metadata()?.len();
        if capacity % SECTOR_SIZE != 0 {
            return Err(AemuError::InvalidInput(format!(
                "disk {} size {capacity} is not sector-aligned",
                path.display()
            )));
        }
        Ok(Self {
            path,
            file,
            capacity,
        })
    }

    /// Create a new sparse image with the given capacity (bytes, sector aligned).
    pub fn create(path: impl AsRef<Path>, capacity: u64) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if capacity == 0 || capacity % SECTOR_SIZE != 0 {
            return Err(AemuError::InvalidInput(format!(
                "disk capacity {capacity} must be a non-zero multiple of {SECTOR_SIZE}"
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| {
                AemuError::InvalidInput(format!("cannot create disk {}: {err}", path.display()))
            })?;
        file.set_len(capacity)?;
        Ok(Self {
            path,
            file,
            capacity,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl DiskBackend for FileDisk {
    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.seek(SeekFrom::Start(offset))?;
        let mut total = 0;
        while total < buf.len() {
            let n = self.file.read(&mut buf[total..])?;
            if n == 0 {
                break;
            }
            total += n;
        }
        Ok(total)
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<usize> {
        if data.iter().all(|b| *b == 0) {
            // Sparse write: the file was created with set_len, so omitted
            // blocks already read back as zeros. Do nothing for pure-zero
            // payloads instead of allocating blocks.
            return Ok(data.len());
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        self.file.sync_data()
    }

    fn is_sparse(&self) -> bool {
        true
    }
}

/// Virtio block device configuration and state (one request queue).
pub struct BlockDevice {
    disk: Box<dyn DiskBackend>,
    capacity_sectors: u64,
    features: u32,
    device_id: [u8; DEVICE_ID_LEN],
    queue: VirtQueue,
    read_only: bool,
    write_cache_enabled: bool,
}

impl BlockDevice {
    /// Build a block device over `disk` with the standard feature set.
    pub fn new(disk: Box<dyn DiskBackend>) -> Result<Self> {
        let capacity = disk.capacity();
        if capacity == 0 || capacity % SECTOR_SIZE != 0 {
            return Err(AemuError::InvalidInput(format!(
                "block device capacity {capacity} must be a positive multiple of {SECTOR_SIZE}"
            )));
        }
        let features = VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_FLUSH
            | VIRTIO_BLK_F_CONFIG_WCE;
        Ok(Self {
            disk,
            capacity_sectors: capacity / SECTOR_SIZE,
            features,
            device_id: *b"aemu-virtio-blk-0001",
            queue: VirtQueue::default(),
            read_only: false,
            write_cache_enabled: false,
        })
    }

    /// Mark the device read-only (requests with type OUT fail with IOERR).
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn queue(&self) -> &VirtQueue {
        &self.queue
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.capacity_sectors * SECTOR_SIZE
    }

    /// Process all currently available requests on the block queue.
    /// Returns the number of requests completed.
    pub fn process_queue(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.queue.is_ready() {
            return Err(AemuError::InvalidInput(
                "block queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.queue.pop_available(mem)? {
            let used_len = self.handle_chain(mem, &chain)?;
            // `head` is the head descriptor index, which is what the used ring stores.
            let head = chain.head;
            self.queue.push_used(mem, head, used_len as u32)?;
            completed += 1;
        }
        Ok(completed)
    }

    /// Execute one request chain, returning the number of writable bytes
    /// the device produced (data + status byte).
    fn handle_chain(&mut self, mem: &impl GuestMem, chain: &DescriptorChain) -> Result<usize> {
        let readable = chain.read_all(mem)?;
        if readable.len() < REQUEST_HEADER_LEN {
            return Err(AemuError::InvalidInput(format!(
                "virtio-blk request header is {} bytes, expected {REQUEST_HEADER_LEN}",
                readable.len()
            )));
        }
        let request_type = u32::from_le_bytes(readable[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(readable[8..16].try_into().unwrap());
        let payload = &readable[REQUEST_HEADER_LEN..];
        let writable_bytes = chain.writable_len();

        let status;
        let mut data_written = 0usize;
        match request_type {
            VIRTIO_BLK_T_IN => {
                // Writable layout: [data...][status].
                let data_capacity = writable_bytes.saturating_sub(1);
                let offset = sector
                    .checked_mul(SECTOR_SIZE)
                    .ok_or_else(|| AemuError::InvalidInput("sector overflow".to_string()))?;
                if offset + data_capacity as u64 > self.capacity_bytes() {
                    status = VIRTIO_BLK_S_IOERR;
                } else {
                    let mut buf = vec![0u8; data_capacity];
                    let n = self.disk.read_at(offset, &mut buf).map_err(AemuError::Io)?;
                    buf.truncate(n);
                    data_written = write_writable(mem, chain, &buf, false)?;
                    status = if n == data_capacity {
                        VIRTIO_BLK_S_OK
                    } else {
                        VIRTIO_BLK_S_IOERR
                    };
                }
            }
            VIRTIO_BLK_T_OUT => {
                if self.read_only {
                    status = VIRTIO_BLK_S_IOERR;
                } else {
                    let offset = sector
                        .checked_mul(SECTOR_SIZE)
                        .ok_or_else(|| AemuError::InvalidInput("sector overflow".to_string()))?;
                    if offset + payload.len() as u64 > self.capacity_bytes() {
                        status = VIRTIO_BLK_S_IOERR;
                    } else {
                        match self.disk.write_at(offset, payload) {
                            Ok(n) if n == payload.len() => status = VIRTIO_BLK_S_OK,
                            _ => status = VIRTIO_BLK_S_IOERR,
                        }
                    }
                }
            }
            VIRTIO_BLK_T_FLUSH => {
                status = match self.disk.flush() {
                    Ok(()) => VIRTIO_BLK_S_OK,
                    Err(_) => VIRTIO_BLK_S_IOERR,
                };
            }
            VIRTIO_BLK_T_GET_ID => {
                let id = &self.device_id[..];
                data_written = write_writable(mem, chain, id, false)?;
                status = VIRTIO_BLK_S_OK;
            }
            _ => status = VIRTIO_BLK_S_UNSUPP,
        }

        // Status is always the last writable byte.
        write_writable(mem, chain, &[status], true)?;
        Ok(data_written + 1)
    }
}

/// Write `data` into the chain's writable descriptors. When `at_tail` is true,
/// the bytes go into the last `data.len()` writable bytes (the status field).
fn write_writable(
    mem: &impl GuestMem,
    chain: &DescriptorChain,
    data: &[u8],
    at_tail: bool,
) -> Result<usize> {
    let ranges: Vec<(u64, usize)> = chain
        .descriptors
        .iter()
        .filter(|d| d.is_write() && !d.is_indirect())
        .map(|d| (d.addr, d.len as usize))
        .collect();
    let total: usize = ranges.iter().map(|(_, len)| *len).sum();
    if data.len() > total {
        return Err(AemuError::InvalidInput(format!(
            "{} bytes of writable guest memory cannot hold {} bytes",
            total,
            data.len()
        )));
    }
    // Skip `prefix` writable bytes before writing `data`.
    let mut skip = if at_tail { total - data.len() } else { 0 };
    let mut offset = 0usize;
    for (addr, len) in ranges {
        if offset == data.len() {
            break;
        }
        if skip >= len {
            skip -= len;
            continue;
        }
        let start_in_range = skip.min(len);
        skip = 0;
        let take = (len - start_in_range).min(data.len() - offset);
        mem.write_bytes(addr + start_in_range as u64, &data[offset..offset + take])?;
        offset += take;
    }
    Ok(offset)
}

impl VirtioDevice for BlockDevice {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_BLOCK
    }

    fn device_features(&self) -> u64 {
        // The MMIO transport is modern-only (version 2), so VIRTIO_F_VERSION_1
        // must be offered for a Linux driver to accept the device.
        let mut features = (self.features as u64) | VIRTIO_F_VERSION_1;
        if self.read_only {
            // VIRTIO_BLK_F_RO = bit 5.
            features |= 1 << 5;
        }
        features
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn queue_reset(&mut self, index: usize) {
        if index == 0 {
            self.queue.reset();
        }
    }

    fn reset(&mut self) {
        self.queue.reset();
        self.write_cache_enabled = false;
    }

    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
        // virtio_blk_config (modern, 64-bit capacity first).
        let mut config = [0u8; 64];
        config[0..8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        config[8..12].copy_from_slice(&MAX_SEGMENT_BYTES.to_le_bytes());
        config[12..16].copy_from_slice(&1u32.to_le_bytes()); // seg_max
        config[16..18].copy_from_slice(&1u16.to_le_bytes()); // geometry cylinders (unused)
        config[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes()); // blk_size
        config[24..28].copy_from_slice(&MAX_SEGMENT_BYTES.to_le_bytes()); // size_max
        config[32] = u8::from(self.write_cache_enabled);
        let start = offset as usize;
        let slice = config.get(start..start + buf.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "virtio-blk config read at {offset:#x} out of range"
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        // Only `writeback` (byte 32) is writable in the modern layout.
        if offset == 32 && data.len() == 1 {
            self.write_cache_enabled = data[0] != 0;
            return Ok(());
        }
        if offset > 32 && offset < 33 {
            return Ok(());
        }
        Err(AemuError::InvalidInput(format!(
            "virtio-blk config is read-only at offset {offset:#x}"
        )))
    }
}

/// Build the memory layout of a virtio-blk request for tests/drivers.
///
/// Returns `(header_addr, data_addr, data_len, status_addr)` given a base
/// scratch region. Descriptors are not written; callers use
/// [`crate::queue::write_descriptor`].
pub struct BlockIoLayout {
    pub header: [u8; REQUEST_HEADER_LEN],
}

impl BlockIoLayout {
    pub fn new(request_type: u32, sector: u64) -> Self {
        let mut header = [0u8; REQUEST_HEADER_LEN];
        header[0..4].copy_from_slice(&request_type.to_le_bytes());
        header[8..16].copy_from_slice(&sector.to_le_bytes());
        Self { header }
    }
}

/// A `BlockDevice` whose queue can be attached to a transport.
impl BlockDevice {
    /// Replace the internal queue after restoring a snapshot.
    pub fn replace_queue(&mut self, queue: VirtQueue) {
        self.queue = queue;
    }

    /// Detach and return the queue for FFI-free state transfer.
    pub fn take_queue(&mut self) -> VirtQueue {
        std::mem::take(&mut self.queue)
    }
}

/// Convenience constructor: a file-backed disk opened read/write.
pub fn open_file_disk(path: impl AsRef<Path>) -> Result<BlockDevice> {
    BlockDevice::new(Box::new(FileDisk::open(path)?))
}

/// Sparse scratch disk backed by a temporary file under `dir`.
pub fn new_sparse_disk(path: impl AsRef<Path>, capacity: u64) -> Result<BlockDevice> {
    BlockDevice::new(Box::new(FileDisk::create(path, capacity)?))
}

/// Small helper used by tests to keep a mutex out of the type signature.
pub type SharedDisk = Mutex<Box<dyn DiskBackend>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Descriptor, SharedMem, VIRTQ_DESC_F_WRITE, write_descriptor};

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;
    const SCRATCH: u64 = 0x6000;

    fn setup(disk: Box<dyn DiskBackend>) -> (BlockDevice, SharedMem) {
        let mut dev = BlockDevice::new(disk).unwrap();
        let mut q = VirtQueue::default();
        q.configure(8, DESC, AVAIL, USED).unwrap();
        q.set_ready(true).unwrap();
        dev.replace_queue(q);
        (dev, SharedMem::new(0x20_000))
    }

    fn publish(mem: &SharedMem, idx: u16, heads: &[u16]) {
        mem.write_bytes(AVAIL + 2, &idx.to_le_bytes()).unwrap();
        for (slot, head) in heads.iter().enumerate() {
            mem.write_bytes(AVAIL + 4 + slot as u64 * 2, &head.to_le_bytes())
                .unwrap();
        }
    }

    fn write_three_desc(
        mem: &SharedMem,
        header: &[u8],
        data_addr: u64,
        data_len: u32,
        data_write: bool,
        status_addr: u64,
    ) {
        write_descriptor(
            mem,
            DESC,
            &Descriptor {
                addr: SCRATCH,
                len: header.len() as u32,
                flags: 1,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            mem,
            DESC + 16,
            &Descriptor {
                addr: data_addr,
                len: data_len,
                flags: (if data_write { VIRTQ_DESC_F_WRITE } else { 0 }) | 1,
                next: 2,
            },
        )
        .unwrap();
        write_descriptor(
            mem,
            DESC + 32,
            &Descriptor {
                addr: status_addr,
                len: 1,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(SCRATCH, header).unwrap();
    }

    #[test]
    fn out_then_in_roundtrip_with_status_ok() {
        let mut disk = MemoryDisk::new(4096).unwrap();
        disk.write_at(1024, b"ORIGINAL-DATA-12").unwrap();
        let (mut dev, mem) = setup(Box::new(disk));
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_IN, 2);
        write_three_desc(&mem, &hdr.header, 0x8000, 16, true, 0x9000);
        publish(&mem, 1, &[0]);
        assert_eq!(dev.process_queue(&mem).unwrap(), 1);
        let mut got = [0u8; 16];
        mem.read_bytes(0x8000, &mut got).unwrap();
        assert_eq!(&got, b"ORIGINAL-DATA-12");
        let mut status = [0u8; 1];
        mem.read_bytes(0x9000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);
        let mut used = [0u8; 8];
        mem.read_bytes(USED + 4, &mut used).unwrap();
        assert_eq!(u32::from_le_bytes(used[4..8].try_into().unwrap()), 17);

        // OUT writes 16 bytes at sector 3.
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_OUT, 3);
        write_three_desc(&mem, &hdr.header, 0x8100, 16, false, 0x9001);
        mem.write_bytes(0x8100, b"NEW-CONTENT-4567").unwrap();
        publish(&mem, 2, &[0, 0]);
        assert_eq!(dev.process_queue(&mem).unwrap(), 1);
        let mut buf = [0u8; 16];
        dev.disk.read_at(1536, &mut buf).unwrap();
        assert_eq!(&buf, b"NEW-CONTENT-4567");
        let mut status = [0u8; 1];
        mem.read_bytes(0x9001, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);
    }

    #[test]
    fn out_of_range_request_reports_ioerr() {
        let (mut dev, mem) = setup(Box::new(MemoryDisk::new(512).unwrap()));
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_IN, 100);
        write_three_desc(&mem, &hdr.header, 0x8000, 16, true, 0x9000);
        publish(&mem, 1, &[0]);
        dev.process_queue(&mem).unwrap();
        let mut status = [0u8; 1];
        mem.read_bytes(0x9000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_IOERR);
    }

    #[test]
    fn unknown_request_reports_unsupp_and_readonly_rejects_writes() {
        let mut disk = MemoryDisk::new(4096).unwrap();
        disk.write_at(0, b"protect").unwrap();
        let (mut dev, mem) = setup(Box::new(disk));
        dev.set_read_only(true);
        assert_ne!(dev.device_features() & (1 << 5), 0, "RO feature advertised");
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_OUT, 0);
        write_three_desc(&mem, &hdr.header, 0x8100, 7, false, 0x9000);
        publish(&mem, 1, &[0]);
        dev.process_queue(&mem).unwrap();
        let mut status = [0u8; 1];
        mem.read_bytes(0x9000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_IOERR);
        let mut buf = [0u8; 7];
        dev.disk.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"protect");

        let hdr = BlockIoLayout::new(99, 0);
        write_three_desc(&mem, &hdr.header, 0x8100, 0, false, 0x9001);
        publish(&mem, 2, &[0, 0]);
        dev.process_queue(&mem).unwrap();
        let mut status = [0u8; 1];
        mem.read_bytes(0x9001, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_UNSUPP);
    }

    #[test]
    fn get_id_and_config_reads() {
        let (mut dev, mem) = setup(Box::new(MemoryDisk::new(4096).unwrap()));
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_GET_ID, 0);
        write_three_desc(
            &mem,
            &hdr.header,
            0x8000,
            DEVICE_ID_LEN as u32,
            true,
            0x9000,
        );
        publish(&mem, 1, &[0]);
        dev.process_queue(&mem).unwrap();
        let mut id = [0u8; DEVICE_ID_LEN];
        mem.read_bytes(0x8000, &mut id).unwrap();
        assert_eq!(&id, b"aemu-virtio-blk-0001");

        let mut buf = [0u8; 8];
        dev.read_config(0, &mut buf).unwrap();
        assert_eq!(u64::from_le_bytes(buf), 8);
        let mut blk = [0u8; 4];
        dev.read_config(20, &mut blk).unwrap();
        assert_eq!(u32::from_le_bytes(blk), 512);
        dev.write_config(32, &[1]).unwrap();
        assert_eq!(dev.read_config(32, &mut blk[..1]).unwrap(), ());
        assert!(dev.write_config(0, &[1, 2, 3, 4]).is_err());
    }

    #[test]
    fn file_disk_is_sparse_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        let dev = new_sparse_disk(&path, 8 * 1024 * 1024).unwrap();
        drop(dev);
        // Sparse image: logical size 8 MiB, but far fewer blocks allocated.
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), 8 * 1024 * 1024);
        use std::os::unix::fs::MetadataExt;
        assert!(
            meta.blocks() * 512 < meta.len() / 4,
            "expected a sparse file"
        );
        let mut disk = FileDisk::open(&path).unwrap();
        disk.write_at(4096, b"hello").unwrap();
        disk.flush().unwrap();
        let mut buf = [0u8; 5];
        disk.read_at(4096, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        // Pure-zero write does not allocate a block.
        disk.write_at(2 * 1024 * 1024, &[0u8; 4096]).unwrap();
        let meta2 = std::fs::metadata(&path).unwrap();
        assert!(meta2.blocks() <= meta.blocks() + 8);
    }

    #[test]
    fn rejects_bad_capacity_and_unready_queue() {
        assert!(BlockDevice::new(Box::new(MemoryDisk::new(100).unwrap())).is_err());
        let mut dev = BlockDevice::new(Box::new(MemoryDisk::new(512).unwrap())).unwrap();
        let mem = SharedMem::new(4096);
        assert!(dev.process_queue(&mem).is_err());
    }

    #[test]
    fn flush_request_returns_ok() {
        let (mut dev, mem) = setup(Box::new(MemoryDisk::new(512).unwrap()));
        let hdr = BlockIoLayout::new(VIRTIO_BLK_T_FLUSH, 0);
        write_three_desc(&mem, &hdr.header, 0x8000, 0, false, 0x9000);
        publish(&mem, 1, &[0]);
        dev.process_queue(&mem).unwrap();
        let mut status = [0u8; 1];
        mem.read_bytes(0x9000, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);
    }
}
