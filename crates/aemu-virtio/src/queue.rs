use aemu_core::{AemuError, Result};

/// Descriptor flags from the virtio split ring specification.
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

const DESC_SIZE: u64 = 16;

/// Minimal guest-memory abstraction used by virtqueue parsing.
///
/// The VMM adapter implements this over its `GuestMemoryMmap`; tests implement
/// it over a `Vec<u8>`. Addresses are guest-physical byte offsets.
pub trait GuestMem {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<()>;
    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<()>;
}

impl GuestMem for Vec<u8> {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let start = usize::try_from(addr).map_err(|_| {
            AemuError::InvalidInput(format!("guest address {addr:#x} out of range"))
        })?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| AemuError::InvalidInput(format!("guest read at {addr:#x} overflows")))?;
        let slice = self.get(start..end).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "guest read [{addr:#x}, {end:#x}) outside {} bytes",
                self.len()
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<()> {
        // `Vec<u8>` does not allow mutation through &self; this impl is only
        // used for read-side parsers. Tests that need writes use `SharedMem`.
        let _ = (addr, data);
        Err(AemuError::Backend(
            "Vec<u8> GuestMem impl is read-only; use SharedMem".to_string(),
        ))
    }
}

/// Cloneable shared guest memory used by unit tests and simple devices.
#[derive(Debug, Clone, Default)]
pub struct SharedMem(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedMem {
    pub fn new(size: usize) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(vec![0u8; size])))
    }

    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(bytes)))
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl GuestMem for SharedMem {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let start = usize::try_from(addr).map_err(|_| {
            AemuError::InvalidInput(format!("guest address {addr:#x} out of range"))
        })?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| AemuError::InvalidInput(format!("guest read at {addr:#x} overflows")))?;
        let total = guard.len();
        let slice = guard.get(start..end).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "guest read [{addr:#x}, {end:#x}) outside {total} bytes"
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let start = usize::try_from(addr).map_err(|_| {
            AemuError::InvalidInput(format!("guest address {addr:#x} out of range"))
        })?;
        let end = start.checked_add(data.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!("guest write at {addr:#x} overflows"))
        })?;
        let total = guard.len();
        let slice = guard.get_mut(start..end).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "guest write [{addr:#x}, {end:#x}) outside {total} bytes"
            ))
        })?;
        slice.copy_from_slice(data);
        Ok(())
    }
}

/// One split virtqueue descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Descriptor {
    pub fn is_write(&self) -> bool {
        self.flags & VIRTQ_DESC_F_WRITE != 0
    }

    pub fn has_next(&self) -> bool {
        self.flags & VIRTQ_DESC_F_NEXT != 0
    }

    pub fn is_indirect(&self) -> bool {
        self.flags & VIRTQ_DESC_F_INDIRECT != 0
    }
}

/// A resolved descriptor chain popped from the available ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptorChain {
    /// Head descriptor index used to identify the chain in the used ring.
    pub head: u16,
    pub descriptors: Vec<Descriptor>,
    /// True when the head descriptor pointed at an indirect table.
    pub indirect: bool,
}

impl DescriptorChain {
    /// Total readable bytes across device-readable descriptors.
    pub fn readable_len(&self) -> usize {
        self.descriptors
            .iter()
            .filter(|d| !d.is_write() && !d.is_indirect())
            .map(|d| d.len as usize)
            .sum()
    }

    /// Total writable bytes across device-writable descriptors.
    pub fn writable_len(&self) -> usize {
        self.descriptors
            .iter()
            .filter(|d| d.is_write() && !d.is_indirect())
            .map(|d| d.len as usize)
            .sum()
    }

    /// Read the readable descriptors into one contiguous buffer.
    pub fn read_all(&self, mem: &impl GuestMem) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.readable_len());
        for desc in &self.descriptors {
            if desc.is_write() || desc.is_indirect() {
                continue;
            }
            let len = usize::try_from(desc.len)
                .map_err(|_| AemuError::InvalidInput("descriptor length overflow".to_string()))?;
            let start = out.len();
            out.resize(start + len, 0);
            mem.read_bytes(desc.addr, &mut out[start..])?;
        }
        Ok(out)
    }

    /// Write `data` across the writable descriptors, returning bytes written.
    /// Extra data beyond the writable capacity is an error so callers never
    /// silently truncate a device response.
    pub fn write_all(&self, mem: &impl GuestMem, data: &[u8]) -> Result<usize> {
        let capacity = self.writable_len();
        if data.len() > capacity {
            return Err(AemuError::InvalidInput(format!(
                "chain can accept {capacity} writable bytes, got {}",
                data.len()
            )));
        }
        let mut offset = 0;
        for desc in &self.descriptors {
            if !desc.is_write() || desc.is_indirect() {
                continue;
            }
            let len = desc.len as usize;
            let take = len.min(data.len() - offset);
            if take > 0 {
                mem.write_bytes(desc.addr, &data[offset..offset + take])?;
                offset += take;
            }
            if offset == data.len() {
                break;
            }
        }
        Ok(offset)
    }
}

/// Split virtqueue state for one queue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VirtQueue {
    pub size: u16,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub ready: bool,
    pub last_avail_idx: u16,
    pub used_idx: u16,
    pub next_avail_idx_for_snapshot: u16,
}

impl VirtQueue {
    /// Configure queue geometry. `size` must be a non-zero power of two no
    /// larger than the virtio maximum of 32768 descriptors.
    pub fn configure(&mut self, size: u16, desc: u64, avail: u64, used: u64) -> Result<()> {
        if size == 0 || !size.is_power_of_two() || size > 32768 {
            return Err(AemuError::InvalidInput(format!(
                "virtqueue size {size} must be a power of two in 1..=32768"
            )));
        }
        if desc == 0 || avail == 0 || used == 0 {
            return Err(AemuError::InvalidInput(
                "virtqueue addresses must be non-zero".to_string(),
            ));
        }
        self.size = size;
        self.desc_addr = desc;
        self.avail_addr = avail;
        self.used_addr = used;
        self.last_avail_idx = 0;
        self.used_idx = 0;
        self.ready = false;
        Ok(())
    }

    /// Mark the queue ready after geometry has been configured.
    pub fn set_ready(&mut self, ready: bool) -> Result<()> {
        if ready && self.size == 0 {
            return Err(AemuError::InvalidInput(
                "queue cannot become ready before QueueNum is set".to_string(),
            ));
        }
        self.ready = ready;
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_ready(&self) -> bool {
        self.ready && self.size != 0
    }

    pub fn desc_location(&self, index: u16) -> Result<u64> {
        if index >= self.size {
            return Err(AemuError::InvalidInput(format!(
                "descriptor index {index} outside queue size {}",
                self.size
            )));
        }
        Ok(self.desc_addr + u64::from(index) * DESC_SIZE)
    }

    pub fn avail_location(&self, slot: u16) -> Result<u64> {
        if slot >= self.size {
            return Err(AemuError::InvalidInput(format!(
                "avail slot {slot} outside queue size {}",
                self.size
            )));
        }
        Ok(self.avail_addr + 4 + u64::from(slot) * 2)
    }

    pub fn used_location(&self, slot: u16) -> Result<u64> {
        if slot >= self.size {
            return Err(AemuError::InvalidInput(format!(
                "used slot {slot} outside queue size {}",
                self.size
            )));
        }
        Ok(self.used_addr + 4 + u64::from(slot) * 8)
    }

    /// Pop the next available descriptor chain, if the driver has published one.
    ///
    /// Wraps correctly at `size`, validates next indices and loops, and parses
    /// one level of indirect descriptor tables. Nested INDIRECT descriptors are
    /// rejected explicitly as unsupported.
    pub fn pop_available(&mut self, mem: &impl GuestMem) -> Result<Option<DescriptorChain>> {
        if !self.is_ready() {
            return Err(AemuError::InvalidInput(
                "virtqueue is not ready".to_string(),
            ));
        }
        let mut idx_bytes = [0u8; 2];
        mem.read_bytes(self.avail_addr + 2, &mut idx_bytes)?;
        let avail_idx = u16::from_le_bytes(idx_bytes);
        if avail_idx == self.last_avail_idx {
            return Ok(None);
        }
        let slot = self.last_avail_idx % self.size;
        let mut head_bytes = [0u8; 2];
        mem.read_bytes(self.avail_location(slot)?, &mut head_bytes)?;
        let head = u16::from_le_bytes(head_bytes);
        if head >= self.size {
            return Err(AemuError::InvalidInput(format!(
                "avail ring head {head} outside queue size {}",
                self.size
            )));
        }
        let first = self.read_desc(mem, self.desc_addr + u64::from(head) * DESC_SIZE)?;

        let (descriptors, indirect) = if first.is_indirect() {
            let table_len = u64::from(first.len);
            if table_len == 0 || table_len % DESC_SIZE != 0 {
                return Err(AemuError::InvalidInput(format!(
                    "indirect descriptor length {table_len} is not a positive multiple of 16"
                )));
            }
            let count = table_len / DESC_SIZE;
            if count > u64::from(self.size) {
                return Err(AemuError::InvalidInput(format!(
                    "indirect table of {count} descriptors exceeds queue size {}",
                    self.size
                )));
            }
            let table = self.follow_table(mem, first.addr, count as u16)?;
            (table, true)
        } else {
            let mut visited = vec![false; self.size as usize];
            let mut chain = Vec::new();
            let mut current = head;
            loop {
                if visited[current as usize] {
                    return Err(AemuError::InvalidInput(format!(
                        "descriptor chain loops at index {current}"
                    )));
                }
                visited[current as usize] = true;
                let desc = if chain.is_empty() {
                    first
                } else {
                    self.read_desc(mem, self.desc_addr + u64::from(current) * DESC_SIZE)?
                };
                if desc.is_indirect() {
                    return Err(AemuError::Unsupported(
                        "INDIRECT flag is only valid on the head descriptor".to_string(),
                    ));
                }
                chain.push(desc);
                if !desc.has_next() {
                    break;
                }
                if desc.next >= self.size {
                    return Err(AemuError::InvalidInput(format!(
                        "next descriptor {} outside queue size {}",
                        desc.next, self.size
                    )));
                }
                if chain.len() >= self.size as usize {
                    return Err(AemuError::InvalidInput(
                        "descriptor chain exceeds queue size".to_string(),
                    ));
                }
                current = desc.next;
            }
            (chain, false)
        };

        self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
        Ok(Some(DescriptorChain {
            head,
            descriptors,
            indirect,
        }))
    }

    fn follow_table(
        &self,
        mem: &impl GuestMem,
        table_addr: u64,
        count: u16,
    ) -> Result<Vec<Descriptor>> {
        let mut table = Vec::with_capacity(count as usize);
        for i in 0..count {
            let desc = self.read_desc(mem, table_addr + u64::from(i) * DESC_SIZE)?;
            if desc.is_indirect() {
                return Err(AemuError::Unsupported(
                    "nested indirect descriptor tables are not supported".to_string(),
                ));
            }
            table.push(desc);
        }
        // The indirect table's entries start at index 0 and form a chain.
        let mut visited = vec![false; count as usize];
        let mut out = Vec::new();
        let mut current = 0u16;
        loop {
            if current >= count {
                return Err(AemuError::InvalidInput(format!(
                    "indirect chain next index {current} outside table of {count}"
                )));
            }
            if visited[current as usize] {
                return Err(AemuError::InvalidInput(format!(
                    "indirect descriptor chain loops at index {current}"
                )));
            }
            visited[current as usize] = true;
            let desc = table[current as usize];
            out.push(desc);
            if !desc.has_next() {
                break;
            }
            current = desc.next;
        }
        Ok(out)
    }

    fn read_desc(&self, mem: &impl GuestMem, addr: u64) -> Result<Descriptor> {
        let mut raw = [0u8; 16];
        mem.read_bytes(addr, &mut raw)?;
        let addr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let flags = u16::from_le_bytes(raw[12..14].try_into().unwrap());
        let next = u16::from_le_bytes(raw[14..16].try_into().unwrap());
        Ok(Descriptor {
            addr,
            len,
            flags,
            next,
        })
    }

    /// Publish a completed chain to the used ring.
    pub fn push_used(&mut self, mem: &impl GuestMem, head: u16, written_len: u32) -> Result<()> {
        if !self.is_ready() {
            return Err(AemuError::InvalidInput(
                "virtqueue is not ready".to_string(),
            ));
        }
        if head >= self.size {
            return Err(AemuError::InvalidInput(format!(
                "used ring id {head} outside queue size {}",
                self.size
            )));
        }
        let slot = self.used_idx % self.size;
        let mut entry = [0u8; 8];
        entry[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        entry[4..8].copy_from_slice(&written_len.to_le_bytes());
        mem.write_bytes(self.used_location(slot)?, &entry)?;
        self.used_idx = self.used_idx.wrapping_add(1);
        mem.write_bytes(self.used_addr + 2, &self.used_idx.to_le_bytes())?;
        Ok(())
    }

    /// Snapshot of host-side queue indices for save/restore.
    pub fn host_state(&self) -> (u16, u16, u16) {
        (
            self.last_avail_idx,
            self.used_idx,
            self.next_avail_idx_for_snapshot,
        )
    }
}

/// Write a descriptor into guest memory (test and driver-side helper).
pub fn write_descriptor(mem: &impl GuestMem, addr: u64, desc: &Descriptor) -> Result<()> {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&desc.addr.to_le_bytes());
    raw[8..12].copy_from_slice(&desc.len.to_le_bytes());
    raw[12..14].copy_from_slice(&desc.flags.to_le_bytes());
    raw[14..16].copy_from_slice(&desc.next.to_le_bytes());
    mem.write_bytes(addr, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEM: usize = 0x10_000;
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;
    const BUF_A: u64 = 0x6000;
    const BUF_B: u64 = 0x7000;

    fn mem_with(s: &SharedMem, addr: u64, bytes: &[u8]) {
        s.write_bytes(addr, bytes).unwrap();
    }

    fn setup(size: u16) -> (VirtQueue, SharedMem) {
        let mut q = VirtQueue::default();
        q.configure(size, DESC, AVAIL, USED).unwrap();
        q.set_ready(true).unwrap();
        (q, SharedMem::new(MEM))
    }

    fn publish_avail(mem: &SharedMem, idx: u16, heads: &[u16]) {
        mem.write_bytes(AVAIL + 2, &idx.to_le_bytes()).unwrap();
        for (slot, head) in heads.iter().enumerate() {
            let addr = AVAIL + 4 + (slot as u64 % 8) * 2;
            mem.write_bytes(addr, &head.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn parses_chained_readable_and_writable_descriptors() {
        let (mut q, mem) = setup(8);
        mem_with(&mem, DESC, &[]);
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 4,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 16,
            &Descriptor {
                addr: BUF_B,
                len: 8,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(BUF_A, b"ping").unwrap();
        publish_avail(&mem, 1, &[0]);
        let chain = q.pop_available(&mem).unwrap().unwrap();
        assert_eq!(chain.head, 0);
        assert_eq!(chain.descriptors.len(), 2);
        assert_eq!(chain.readable_len(), 4);
        assert_eq!(chain.writable_len(), 8);
        assert_eq!(chain.read_all(&mem).unwrap(), b"ping");
        assert_eq!(chain.write_all(&mem, b"pong!").unwrap(), 5);
        let mut written = [0u8; 5];
        mem.read_bytes(BUF_B, &mut written).unwrap();
        assert_eq!(&written, b"pong!");
        assert!(q.pop_available(&mem).unwrap().is_none());

        q.push_used(&mem, 0, 5).unwrap();
        let mut entry = [0u8; 8];
        mem.read_bytes(USED + 4, &mut entry).unwrap();
        assert_eq!(u32::from_le_bytes(entry[0..4].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(entry[4..8].try_into().unwrap()), 5);
        let mut idx = [0u8; 2];
        mem.read_bytes(USED + 2, &mut idx).unwrap();
        assert_eq!(u16::from_le_bytes(idx), 1);
    }

    #[test]
    fn avail_and_used_rings_wrap_around() {
        let (mut q, mem) = setup(4);
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 1,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        // Publish four entries, consume them, then publish a fifth.
        for i in 0..4u16 {
            mem.write_bytes(AVAIL + 2, &(i + 1).to_le_bytes()).unwrap();
            mem.write_bytes(AVAIL + 4 + u64::from(i) * 2, &0u16.to_le_bytes())
                .unwrap();
            let chain = q.pop_available(&mem).unwrap().unwrap();
            q.push_used(&mem, chain.head, 0).unwrap();
        }
        mem.write_bytes(AVAIL + 2, &5u16.to_le_bytes()).unwrap();
        mem.write_bytes(AVAIL + 4, &0u16.to_le_bytes()).unwrap();
        let chain = q.pop_available(&mem).unwrap().unwrap();
        q.push_used(&mem, chain.head, 0).unwrap();
        let mut idx = [0u8; 2];
        mem.read_bytes(USED + 2, &mut idx).unwrap();
        assert_eq!(u16::from_le_bytes(idx), 5);
        // Used entry for the fifth chain wraps back to slot 0; its id is
        // the head descriptor index (0) and the length is zero.
        let mut entry = [0u8; 8];
        mem.read_bytes(USED + 4, &mut entry).unwrap();
        assert_eq!(entry, [0u8; 8]);
    }

    #[test]
    fn rejects_loops_and_out_of_range_next() {
        let (mut q, mem) = setup(4);
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 1,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 16,
            &Descriptor {
                addr: BUF_A,
                len: 1,
                flags: VIRTQ_DESC_F_NEXT,
                next: 0,
            },
        )
        .unwrap();
        publish_avail(&mem, 1, &[0]);
        let err = q.pop_available(&mem).unwrap_err();
        assert!(err.to_string().contains("loops"), "{err}");

        let (mut q, mem) = setup(4);
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 1,
                flags: VIRTQ_DESC_F_NEXT,
                next: 9,
            },
        )
        .unwrap();
        publish_avail(&mem, 1, &[0]);
        let err = q.pop_available(&mem).unwrap_err();
        assert!(err.to_string().contains("outside queue size"), "{err}");
    }

    #[test]
    fn parses_indirect_table_and_rejects_nesting() {
        let (mut q, mem) = setup(4);
        // Head descriptor points at an indirect table at BUF_A with 2 entries.
        write_descriptor(
            &mem,
            BUF_A,
            &Descriptor {
                addr: BUF_B,
                len: 3,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            BUF_A + 16,
            &Descriptor {
                addr: BUF_B + 16,
                len: 5,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 32,
                flags: VIRTQ_DESC_F_INDIRECT,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(BUF_B, b"abc").unwrap();
        publish_avail(&mem, 1, &[0]);
        let chain = q.pop_available(&mem).unwrap().unwrap();
        assert!(chain.indirect);
        assert_eq!(chain.descriptors.len(), 2);
        assert_eq!(chain.read_all(&mem).unwrap(), b"abc");
        assert_eq!(chain.writable_len(), 5);

        // Nested indirect: table entry 0 itself has INDIRECT set.
        let (mut q2, mem2) = setup(4);
        write_descriptor(
            &mem2,
            BUF_A,
            &Descriptor {
                addr: BUF_B,
                len: 16,
                flags: VIRTQ_DESC_F_INDIRECT,
                next: 0,
            },
        )
        .unwrap();
        write_descriptor(
            &mem2,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 16,
                flags: VIRTQ_DESC_F_INDIRECT,
                next: 0,
            },
        )
        .unwrap();
        publish_avail(&mem2, 1, &[0]);
        let err = q2.pop_available(&mem2).unwrap_err();
        assert_eq!(err.code(), "unsupported");
    }

    #[test]
    fn rejects_bad_queue_configuration_and_overflow_write() {
        let mut q = VirtQueue::default();
        assert!(q.configure(0, DESC, AVAIL, USED).is_err());
        assert!(q.configure(3, DESC, AVAIL, USED).is_err());
        assert!(q.configure(4, 0, AVAIL, USED).is_err());
        assert!(q.set_ready(true).is_err());
        let mut q = VirtQueue::default();
        q.configure(4, DESC, AVAIL, USED).unwrap();
        q.set_ready(true).unwrap();
        let mem = SharedMem::new(MEM);
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: BUF_A,
                len: 2,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish_avail(&mem, 1, &[0]);
        let chain = q.pop_available(&mem).unwrap().unwrap();
        let err = chain.write_all(&mem, b"too long").unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }
}
