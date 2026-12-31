//! Virtio-gpu 2D device model (device id 16).
//!
//! Implements the control queue subset a Linux/Android `virtio-gpu` DRM driver
//! needs for dumb-buffer scanout: `GET_DISPLAY_INFO`, `RESOURCE_CREATE_2D`,
//! `RESOURCE_ATTACH_BACKING`, `TRANSFER_TO_HOST_2D`, `SET_SCANOUT`,
//! `RESOURCE_FLUSH`, `RESOURCE_DETACH_BACKING` and `RESOURCE_UNREF`. There is
//! no 3D, EDID, blob or context support; unsupported commands are answered
//! with `VIRTIO_GPU_RESP_ERR_UNSPEC`.
//!
//! Scanout 0 is backed by an [`aemu_graphics::Framebuffer`] (RGBA8888) that is
//! rebuilt whenever the resource bound to scanout 0 is flushed. The framebuffer
//! is the hand-off point for the software compositor and MCP screenshots.

use crate::mmio::{DEVICE_TYPE_GPU, VIRTIO_F_VERSION_1, VirtioDevice};
use crate::queue::{GuestMem, VirtQueue};
use aemu_core::{AemuError, Result};
use aemu_graphics::Framebuffer;
use std::collections::BTreeMap;

/// Control queue index.
pub const GPU_CONTROL_QUEUE: usize = 0;
/// Cursor queue index (commands on this queue never produce a response).
pub const GPU_CURSOR_QUEUE: usize = 1;

/// Device-specific feature bits (none advertised; 2D only).
pub const VIRTIO_GPU_F_EDID: u32 = 1 << 1;

/// Control command types.
pub const GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const GPU_CMD_GET_EDID: u32 = 0x010a;
pub const GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

/// Response types.
pub const GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub const GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub const GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

/// Supported pixel formats.
pub const GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
pub const GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
pub const GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
pub const GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
pub const GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
pub const GPU_FORMAT_A8B8G8R8_UNORM: u32 = 121;
pub const GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

/// Scanouts described in `GET_DISPLAY_INFO` (spec maximum).
pub const GPU_MAX_SCANOUTS: usize = 16;
/// Number of scanouts this device enables (scanout 0 only).
pub const GPU_NUM_SCANOUTS: u32 = 1;

pub const FLAG_FENCE: u32 = 1 << 0;
pub const FLAG_INFO_RING_IDX: u32 = 1 << 1;

const CTRL_HDR_LEN: usize = 24;
/// 24-byte header plus `16 * 24` display descriptors.
const DISPLAY_INFO_LEN: usize = CTRL_HDR_LEN + GPU_MAX_SCANOUTS * 24;
const CONFIG_LEN: usize = 16;

/// Maximum resource side length in pixels.
pub const MAX_RESOURCE_DIMENSION: u32 = 16_384;
/// Maximum bytes of host memory one 2D resource may allocate.
pub const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of resources alive at once.
pub const MAX_RESOURCES: usize = 4096;
/// Maximum scatter-gather entries accepted in `RESOURCE_ATTACH_BACKING`.
pub const MAX_BACKING_ENTRIES: u32 = 16_384;

/// Device-specific configuration (`struct virtio_gpu_config`).
const CFG_EVENTS_READ: usize = 0;
const CFG_EVENTS_CLEAR: usize = 4;
const CFG_NUM_SCANOUTS: usize = 8;
const CFG_NUM_CAPSETS: usize = 12;

/// One pixel format's source-byte layout inside a 32-bit pixel.
struct PixelLayout {
    r: usize,
    g: usize,
    b: usize,
    a: usize,
    /// `true` when byte `a` is real alpha; otherwise alpha is forced to 255.
    has_alpha: bool,
}

fn pixel_layout(format: u32) -> Option<PixelLayout> {
    let layout = match format {
        GPU_FORMAT_B8G8R8A8_UNORM => PixelLayout {
            r: 2,
            g: 1,
            b: 0,
            a: 3,
            has_alpha: true,
        },
        GPU_FORMAT_B8G8R8X8_UNORM => PixelLayout {
            r: 2,
            g: 1,
            b: 0,
            a: 3,
            has_alpha: false,
        },
        GPU_FORMAT_A8R8G8B8_UNORM => PixelLayout {
            r: 1,
            g: 2,
            b: 3,
            a: 0,
            has_alpha: true,
        },
        GPU_FORMAT_X8R8G8B8_UNORM => PixelLayout {
            r: 1,
            g: 2,
            b: 3,
            a: 0,
            has_alpha: false,
        },
        GPU_FORMAT_R8G8B8A8_UNORM => PixelLayout {
            r: 0,
            g: 1,
            b: 2,
            a: 3,
            has_alpha: true,
        },
        GPU_FORMAT_X8B8G8R8_UNORM => PixelLayout {
            r: 3,
            g: 2,
            b: 1,
            a: 0,
            has_alpha: false,
        },
        GPU_FORMAT_A8B8G8R8_UNORM => PixelLayout {
            r: 3,
            g: 2,
            b: 1,
            a: 0,
            has_alpha: true,
        },
        GPU_FORMAT_R8G8B8X8_UNORM => PixelLayout {
            r: 0,
            g: 1,
            b: 2,
            a: 3,
            has_alpha: false,
        },
        _ => return None,
    };
    Some(layout)
}

/// A 2D resource: host-side pixel storage plus its guest backing list.
#[derive(Debug, Clone)]
struct Resource {
    format: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
    backing: Vec<(u64, u32)>,
}

impl Resource {
    fn byte_len(&self) -> usize {
        self.data.len()
    }
}

/// Parsed `virtio_gpu_ctrl_hdr`.
#[derive(Debug, Clone, Copy)]
struct CtrlHdr {
    kind: u32,
    flags: u32,
    fence_id: u64,
    ctx_id: u32,
    ring_idx: u8,
}

impl CtrlHdr {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < CTRL_HDR_LEN {
            return None;
        }
        Some(Self {
            kind: le_u32(bytes, 0)?,
            flags: le_u32(bytes, 4)?,
            fence_id: le_u64(bytes, 8)?,
            ctx_id: le_u32(bytes, 16)?,
            ring_idx: *bytes.get(20)?,
        })
    }
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let chunk = bytes.get(offset..offset + 4)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(chunk);
    Some(u32::from_le_bytes(raw))
}

fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let chunk = bytes.get(offset..offset + 8)?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(chunk);
    Some(u64::from_le_bytes(raw))
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Host-side state of a virtio-gpu device.
pub struct GpuDevice {
    control: VirtQueue,
    cursor: VirtQueue,
    width: u32,
    height: u32,
    resources: BTreeMap<u32, Resource>,
    /// Resource id currently bound to scanout 0 (`None` when disabled).
    scanout: Option<u32>,
    framebuffer: Option<Framebuffer>,
    commands: u64,
    flushes: u64,
    events_clear: u32,
}

impl GpuDevice {
    /// Create a device with scanout 0 sized `width` x `height` pixels.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(AemuError::InvalidInput(format!(
                "virtio-gpu display must be non-zero (got {width}x{height})"
            )));
        }
        if width > MAX_RESOURCE_DIMENSION || height > MAX_RESOURCE_DIMENSION {
            return Err(AemuError::InvalidInput(format!(
                "virtio-gpu display {width}x{height} exceeds {MAX_RESOURCE_DIMENSION} px per side"
            )));
        }
        Ok(Self {
            control: VirtQueue::default(),
            cursor: VirtQueue::default(),
            width,
            height,
            resources: BTreeMap::new(),
            scanout: None,
            framebuffer: None,
            commands: 0,
            flushes: 0,
            events_clear: 0,
        })
    }

    /// Configured display width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Configured display height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The RGBA8888 scanout image last produced by a flush, if any.
    pub fn framebuffer(&self) -> Option<&Framebuffer> {
        self.framebuffer.as_ref()
    }

    /// Resource id currently bound to scanout 0, if the scanout is enabled.
    pub fn scanout_resource(&self) -> Option<u32> {
        self.scanout
    }

    /// Number of live 2D resources.
    pub fn resource_count(&self) -> usize {
        self.resources.len()
    }

    /// Total control commands processed since construction.
    pub fn command_count(&self) -> u64 {
        self.commands
    }

    /// Total `RESOURCE_FLUSH` commands processed since construction.
    pub fn flush_count(&self) -> u64 {
        self.flushes
    }

    pub fn queues(&self) -> [&VirtQueue; 2] {
        [&self.control, &self.cursor]
    }

    /// Mutable access to a queue (used by tests and snapshot restore).
    pub fn queue_mut(&mut self, index: usize) -> Option<&mut VirtQueue> {
        match index {
            GPU_CONTROL_QUEUE => Some(&mut self.control),
            GPU_CURSOR_QUEUE => Some(&mut self.cursor),
            _ => None,
        }
    }

    /// Process every available descriptor on the given queue index.
    pub fn process_queue(&mut self, index: usize, mem: &impl GuestMem) -> Result<usize> {
        match index {
            GPU_CONTROL_QUEUE => self.process_control(mem),
            GPU_CURSOR_QUEUE => self.process_cursor(mem),
            other => Err(AemuError::InvalidInput(format!(
                "virtio-gpu has no queue {other}"
            ))),
        }
    }

    fn process_control(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.control.is_ready() {
            return Err(AemuError::InvalidInput(
                "gpu control queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.control.pop_available(mem)? {
            let request = chain.read_all(mem)?;
            let response = self.handle_command(&request, mem);
            let written = chain.write_all(mem, &response)?;
            self.control.push_used(mem, chain.head, written as u32)?;
            self.commands = self.commands.saturating_add(1);
            completed += 1;
        }
        Ok(completed)
    }

    fn process_cursor(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.cursor.is_ready() {
            return Err(AemuError::InvalidInput(
                "gpu cursor queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.cursor.pop_available(mem)? {
            // Cursor updates carry no response buffer.
            self.cursor.push_used(mem, chain.head, 0)?;
            self.commands = self.commands.saturating_add(1);
            completed += 1;
        }
        Ok(completed)
    }

    /// Build a response for one control command. Never fails: protocol errors
    /// become `VIRTIO_GPU_RESP_ERR_*` headers so the driver can recover.
    fn handle_command(&mut self, request: &[u8], mem: &impl GuestMem) -> Vec<u8> {
        let Some(hdr) = CtrlHdr::parse(request) else {
            let mut out = Vec::with_capacity(CTRL_HDR_LEN);
            push_ctrl_hdr(&mut out, GPU_RESP_ERR_UNSPEC, None);
            return out;
        };
        let (resp_type, payload) = match hdr.kind {
            GPU_CMD_GET_DISPLAY_INFO => (GPU_RESP_OK_DISPLAY_INFO, self.display_info_payload()),
            GPU_CMD_RESOURCE_CREATE_2D => (self.create_2d(request), Vec::new()),
            GPU_CMD_RESOURCE_UNREF => (self.unref_resource(request), Vec::new()),
            GPU_CMD_SET_SCANOUT => (self.set_scanout(request), Vec::new()),
            GPU_CMD_RESOURCE_FLUSH => (self.flush_resource(request), Vec::new()),
            GPU_CMD_TRANSFER_TO_HOST_2D => (self.transfer_to_host_2d(request, mem), Vec::new()),
            GPU_CMD_RESOURCE_ATTACH_BACKING => (self.attach_backing(request), Vec::new()),
            GPU_CMD_RESOURCE_DETACH_BACKING => (self.detach_backing(request), Vec::new()),
            GPU_CMD_UPDATE_CURSOR | GPU_CMD_MOVE_CURSOR => {
                (GPU_RESP_ERR_INVALID_PARAMETER, Vec::new())
            }
            _ => (GPU_RESP_ERR_UNSPEC, Vec::new()),
        };
        let mut out = Vec::with_capacity(CTRL_HDR_LEN + payload.len());
        push_ctrl_hdr(&mut out, resp_type, Some(&hdr));
        out.extend_from_slice(&payload);
        out
    }

    fn display_info_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(DISPLAY_INFO_LEN - CTRL_HDR_LEN);
        for index in 0..GPU_MAX_SCANOUTS {
            if index == 0 {
                put_u32(&mut out, 0);
                put_u32(&mut out, 0);
                put_u32(&mut out, self.width);
                put_u32(&mut out, self.height);
                put_u32(&mut out, 1);
                put_u32(&mut out, 0);
            } else {
                out.extend_from_slice(&[0u8; 24]);
            }
        }
        out
    }

    fn create_2d(&mut self, request: &[u8]) -> u32 {
        let (Some(id), Some(format), Some(width), Some(height)) = (
            le_u32(request, 24),
            le_u32(request, 28),
            le_u32(request, 32),
            le_u32(request, 36),
        ) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        if pixel_layout(format).is_none() {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        if width == 0
            || height == 0
            || width > MAX_RESOURCE_DIMENSION
            || height > MAX_RESOURCE_DIMENSION
        {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let Some(bytes) = (u64::from(width))
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return GPU_RESP_ERR_OUT_OF_MEMORY;
        };
        if bytes > MAX_RESOURCE_BYTES {
            return GPU_RESP_ERR_OUT_OF_MEMORY;
        }
        if self.resources.contains_key(&id) {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        }
        if self.resources.len() >= MAX_RESOURCES {
            return GPU_RESP_ERR_OUT_OF_MEMORY;
        }
        let Ok(len) = usize::try_from(bytes) else {
            return GPU_RESP_ERR_OUT_OF_MEMORY;
        };
        self.resources.insert(
            id,
            Resource {
                format,
                width,
                height,
                data: vec![0; len],
                backing: Vec::new(),
            },
        );
        GPU_RESP_OK_NODATA
    }

    fn unref_resource(&mut self, request: &[u8]) -> u32 {
        let Some(id) = le_u32(request, 24) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        if self.resources.remove(&id).is_none() {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        }
        if self.scanout == Some(id) {
            self.scanout = None;
            self.framebuffer = None;
        }
        GPU_RESP_OK_NODATA
    }

    fn set_scanout(&mut self, request: &[u8]) -> u32 {
        let (Some(scanout_id), Some(id)) = (le_u32(request, 40), le_u32(request, 44)) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        if scanout_id != 0 {
            return GPU_RESP_ERR_INVALID_SCANOUT_ID;
        }
        if id == 0 {
            self.scanout = None;
            self.framebuffer = None;
            return GPU_RESP_OK_NODATA;
        }
        if !self.resources.contains_key(&id) {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        }
        self.scanout = Some(id);
        GPU_RESP_OK_NODATA
    }

    fn flush_resource(&mut self, request: &[u8]) -> u32 {
        let Some(id) = le_u32(request, 40) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        let Some(resource) = self.resources.get(&id) else {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        };
        self.flushes = self.flushes.saturating_add(1);
        if self.scanout == Some(id) {
            self.framebuffer = to_rgba_framebuffer(resource);
        }
        GPU_RESP_OK_NODATA
    }

    fn attach_backing(&mut self, request: &[u8]) -> u32 {
        let (Some(id), Some(entries)) = (le_u32(request, 24), le_u32(request, 28)) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        if entries == 0 || entries > MAX_BACKING_ENTRIES {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let Some(entries_len) = (entries as usize).checked_mul(16) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        let Some(end) = 32usize.checked_add(entries_len) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        if request.len() < end {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let Some(resource) = self.resources.get_mut(&id) else {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        };
        if !resource.backing.is_empty() {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let mut backing = Vec::with_capacity(entries as usize);
        let mut total: u64 = 0;
        for index in 0..entries as usize {
            let offset = 32 + index * 16;
            let Some(addr) = le_u64(request, offset) else {
                return GPU_RESP_ERR_INVALID_PARAMETER;
            };
            let Some(length) = le_u32(request, offset + 8) else {
                return GPU_RESP_ERR_INVALID_PARAMETER;
            };
            if length == 0 {
                return GPU_RESP_ERR_INVALID_PARAMETER;
            }
            total = total.saturating_add(u64::from(length));
            backing.push((addr, length));
        }
        if total < resource.byte_len() as u64 {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        resource.backing = backing;
        GPU_RESP_OK_NODATA
    }

    fn detach_backing(&mut self, request: &[u8]) -> u32 {
        let Some(id) = le_u32(request, 24) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        let Some(resource) = self.resources.get_mut(&id) else {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        };
        resource.backing.clear();
        GPU_RESP_OK_NODATA
    }

    fn transfer_to_host_2d(&mut self, request: &[u8], mem: &impl GuestMem) -> u32 {
        let (Some(x), Some(y), Some(width), Some(height), Some(offset), Some(id)) = (
            le_u32(request, 24),
            le_u32(request, 28),
            le_u32(request, 32),
            le_u32(request, 36),
            le_u64(request, 40),
            le_u32(request, 48),
        ) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        let Some(resource) = self.resources.get_mut(&id) else {
            return GPU_RESP_ERR_INVALID_RESOURCE_ID;
        };
        if resource.backing.is_empty() {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let rect_w = if width == 0 {
            resource.width.saturating_sub(x)
        } else {
            width
        };
        let rect_h = if height == 0 {
            resource.height.saturating_sub(y)
        } else {
            height
        };
        if x >= resource.width || y >= resource.height || rect_w == 0 || rect_h == 0 {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        }
        let rect_w = rect_w.min(resource.width - x);
        let rect_h = rect_h.min(resource.height - y);
        let Some(row_bytes) = usize::try_from(rect_w).ok().and_then(|w| w.checked_mul(4)) else {
            return GPU_RESP_ERR_INVALID_PARAMETER;
        };
        // `offset` points at the top-left pixel of the rectangle in the
        // backing; consecutive rectangle rows are `resource.width * 4` bytes
        // apart (the resource stride), per the virtio-gpu specification.
        let stride = resource.width as u64 * 4;
        let mut row_start = offset;
        let row_stride = resource.width as usize * 4;
        let Resource { data, backing, .. } = resource;
        let mut scratch = vec![0u8; row_bytes];
        for row in 0..rect_h as usize {
            if !read_backing(backing, row_start, &mut scratch, mem) {
                return GPU_RESP_ERR_UNSPEC;
            }
            let dst = ((y as usize + row) * row_stride) + (x as usize) * 4;
            let Some(target) = data.get_mut(dst..dst + row_bytes) else {
                return GPU_RESP_ERR_UNSPEC;
            };
            target.copy_from_slice(&scratch);
            let Some(next) = row_start.checked_add(stride) else {
                return GPU_RESP_ERR_INVALID_PARAMETER;
            };
            row_start = next;
        }
        GPU_RESP_OK_NODATA
    }
}

/// Copy `out.len()` bytes starting at byte `start` of a linear guest buffer
/// spread across `backing` scatter-gather entries.
fn read_backing(backing: &[(u64, u32)], start: u64, out: &mut [u8], mem: &impl GuestMem) -> bool {
    let mut skip = start;
    let mut filled = 0usize;
    for &(addr, length) in backing {
        let entry_len = u64::from(length);
        if skip >= entry_len {
            skip -= entry_len;
            continue;
        }
        let available = (entry_len - skip) as usize;
        let take = available.min(out.len() - filled);
        if take == 0 {
            return filled == out.len();
        }
        let Some(guest_addr) = addr.checked_add(skip) else {
            return false;
        };
        if mem
            .read_bytes(guest_addr, &mut out[filled..filled + take])
            .is_err()
        {
            return false;
        }
        filled += take;
        skip = 0;
        if filled == out.len() {
            return true;
        }
    }
    false
}

fn push_ctrl_hdr(out: &mut Vec<u8>, resp_type: u32, request: Option<&CtrlHdr>) {
    let flags = request
        .map(|hdr| hdr.flags & (FLAG_FENCE | FLAG_INFO_RING_IDX))
        .unwrap_or(0);
    let fence_id = match request {
        Some(hdr) if flags & FLAG_FENCE != 0 => hdr.fence_id,
        _ => 0,
    };
    put_u32(out, resp_type);
    put_u32(out, flags);
    out.extend_from_slice(&fence_id.to_le_bytes());
    put_u32(out, request.map(|hdr| hdr.ctx_id).unwrap_or(0));
    out.push(request.map(|hdr| hdr.ring_idx).unwrap_or(0));
    out.extend_from_slice(&[0, 0, 0]);
}

/// Convert a resource's pixels to an RGBA8888 [`Framebuffer`].
fn to_rgba_framebuffer(resource: &Resource) -> Option<Framebuffer> {
    let layout = pixel_layout(resource.format)?;
    let mut rgba = Vec::with_capacity(resource.data.len());
    for pixel in resource.data.chunks_exact(4) {
        let alpha = if layout.has_alpha {
            pixel[layout.a]
        } else {
            255
        };
        rgba.extend_from_slice(&[pixel[layout.r], pixel[layout.g], pixel[layout.b], alpha]);
    }
    Framebuffer::from_rgba(resource.width, resource.height, rgba).ok()
}

impl VirtioDevice for GpuDevice {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_GPU
    }

    fn device_features(&self) -> u64 {
        // 2D only: no VIRGL, EDID, UUID, blob or context-init features.
        VIRTIO_F_VERSION_1
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn queue_reset(&mut self, _index: usize) {}

    fn reset(&mut self) {
        self.control.reset();
        self.cursor.reset();
        self.resources.clear();
        self.scanout = None;
        self.framebuffer = None;
        self.events_clear = 0;
        // Telemetry counters survive a reset for post-mortem inspection.
    }

    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let mut config = [0u8; CONFIG_LEN];
        config[CFG_EVENTS_READ..CFG_EVENTS_READ + 4].copy_from_slice(&0u32.to_le_bytes());
        config[CFG_EVENTS_CLEAR..CFG_EVENTS_CLEAR + 4]
            .copy_from_slice(&self.events_clear.to_le_bytes());
        config[CFG_NUM_SCANOUTS..CFG_NUM_SCANOUTS + 4]
            .copy_from_slice(&GPU_NUM_SCANOUTS.to_le_bytes());
        config[CFG_NUM_CAPSETS..CFG_NUM_CAPSETS + 4].copy_from_slice(&0u32.to_le_bytes());
        let start = offset as usize;
        let slice = config.get(start..start + buf.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "virtio-gpu config read at {offset:#x} length {} out of range",
                buf.len()
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let start = offset as usize;
        let end = start.checked_add(data.len()).ok_or_else(|| {
            AemuError::InvalidInput("virtio-gpu config write overflows".to_string())
        })?;
        if end > CONFIG_LEN {
            return Err(AemuError::InvalidInput(format!(
                "virtio-gpu config write [{start:#x}, {end:#x}) out of range"
            )));
        }
        // Only events_clear is writable; writes are accepted as event
        // acknowledgements (this device never raises config-change events).
        if start < CFG_NUM_SCANOUTS && end > CFG_EVENTS_CLEAR {
            for (index, byte) in data.iter().enumerate() {
                if start + index >= CFG_EVENTS_CLEAR && start + index < CFG_NUM_SCANOUTS {
                    self.events_clear |= u32::from(*byte);
                }
            }
            Ok(())
        } else {
            Err(AemuError::InvalidInput(format!(
                "virtio-gpu config is read-only at offset {offset:#x}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::SharedMem;
    use crate::queue::{Descriptor, write_descriptor};

    const REQ_ADDR: u64 = 0x10_000;
    const RESP_ADDR: u64 = 0x20_000;
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;
    const MEM_SIZE: usize = 0x40_000;

    struct Harness {
        dev: GpuDevice,
        mem: SharedMem,
        avail_idx: u16,
    }

    impl Harness {
        fn new(width: u32, height: u32) -> Self {
            let mut dev = GpuDevice::new(width, height).unwrap();
            for i in 0..2u64 {
                let base = 0x2000 * (i + 1);
                let q = dev.queue_mut(i as usize).unwrap();
                q.configure(16, DESC + base, AVAIL + base, USED + base)
                    .unwrap();
                q.set_ready(true).unwrap();
            }
            Self {
                dev,
                mem: SharedMem::new(MEM_SIZE),
                avail_idx: 0,
            }
        }

        fn submit(&mut self, queue: usize, request: &[u8], resp_cap: usize) -> Vec<u8> {
            let base = 0x2000 * (queue as u64 + 1);
            let (desc, avail, used) = (DESC + base, AVAIL + base, USED + base);
            self.mem.write_bytes(REQ_ADDR, request).unwrap();
            write_descriptor(
                &self.mem,
                desc,
                &Descriptor {
                    addr: REQ_ADDR,
                    len: request.len() as u32,
                    flags: 1,
                    next: 1,
                },
            )
            .unwrap();
            write_descriptor(
                &self.mem,
                desc + 16,
                &Descriptor {
                    addr: RESP_ADDR,
                    len: resp_cap as u32,
                    flags: crate::queue::VIRTQ_DESC_F_WRITE,
                    next: 0,
                },
            )
            .unwrap();
            let slot = self.avail_idx % 16;
            self.avail_idx = self.avail_idx.wrapping_add(1);
            self.mem
                .write_bytes(avail + 2, &self.avail_idx.to_le_bytes())
                .unwrap();
            self.mem
                .write_bytes(avail + 4 + u64::from(slot) * 2, &0u16.to_le_bytes())
                .unwrap();
            self.dev.process_queue(queue, &self.mem).unwrap();
            let mut used_entry = [0u8; 8];
            self.mem
                .read_bytes(used + 4 + u64::from(slot) * 8, &mut used_entry)
                .unwrap();
            let len =
                u32::from_le_bytes([used_entry[4], used_entry[5], used_entry[6], used_entry[7]])
                    as usize;
            let mut out = vec![0u8; len];
            if len > 0 {
                self.mem.read_bytes(RESP_ADDR, &mut out).unwrap();
            }
            out
        }

        fn command(&mut self, request: &[u8]) -> Vec<u8> {
            self.submit(0, request, 4096)
        }
    }

    fn ctrl(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_u32(&mut out, kind);
        put_u32(&mut out, 0);
        out.extend_from_slice(&0u64.to_le_bytes());
        put_u32(&mut out, 0);
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(body);
        out
    }

    fn resp_type(bytes: &[u8]) -> u32 {
        le_u32(bytes, 0).unwrap()
    }

    fn create_2d_request(id: u32, format: u32, width: u32, height: u32) -> Vec<u8> {
        let mut body = Vec::new();
        put_u32(&mut body, id);
        put_u32(&mut body, format);
        put_u32(&mut body, width);
        put_u32(&mut body, height);
        ctrl(GPU_CMD_RESOURCE_CREATE_2D, &body)
    }

    fn attach_backing_request(id: u32, entries: &[(u64, u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        put_u32(&mut body, id);
        put_u32(&mut body, entries.len() as u32);
        for &(addr, len) in entries {
            body.extend_from_slice(&addr.to_le_bytes());
            put_u32(&mut body, len);
            put_u32(&mut body, 0);
        }
        ctrl(GPU_CMD_RESOURCE_ATTACH_BACKING, &body)
    }

    fn transfer_request(id: u32, x: u32, y: u32, width: u32, height: u32, offset: u64) -> Vec<u8> {
        let mut body = Vec::new();
        for value in [x, y, width, height] {
            put_u32(&mut body, value);
        }
        body.extend_from_slice(&offset.to_le_bytes());
        put_u32(&mut body, id);
        put_u32(&mut body, 0);
        ctrl(GPU_CMD_TRANSFER_TO_HOST_2D, &body)
    }

    fn set_scanout_request(scanout_id: u32, id: u32, width: u32, height: u32) -> Vec<u8> {
        let mut body = Vec::new();
        for value in [0, 0, width, height, scanout_id, id] {
            put_u32(&mut body, value);
        }
        ctrl(GPU_CMD_SET_SCANOUT, &body)
    }

    fn flush_request(id: u32, width: u32, height: u32) -> Vec<u8> {
        let mut body = Vec::new();
        for value in [0, 0, width, height, id, 0] {
            put_u32(&mut body, value);
        }
        ctrl(GPU_CMD_RESOURCE_FLUSH, &body)
    }

    const PIXELS: u64 = 0x30_000;

    /// Create a `w`x`h` resource `id`, attach `pixels` as its backing, and
    /// transfer the whole buffer from guest memory.
    fn upload(h: &mut Harness, id: u32, format: u32, w: u32, hgt: u32, pixels: &[u8]) {
        h.mem.write_bytes(PIXELS, pixels).unwrap();
        assert_eq!(
            resp_type(&h.command(&create_2d_request(id, format, w, hgt))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(
                id,
                &[(PIXELS, pixels.len() as u32)]
            ))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(
            resp_type(&h.command(&transfer_request(id, 0, 0, w, hgt, 0))),
            GPU_RESP_OK_NODATA
        );
    }

    #[test]
    fn display_info_reports_configured_mode() {
        let mut h = Harness::new(1280, 720);
        assert_eq!(h.dev.width(), 1280);
        assert_eq!(h.dev.height(), 720);
        let resp = h.command(&ctrl(GPU_CMD_GET_DISPLAY_INFO, &[]));
        assert_eq!(resp.len(), DISPLAY_INFO_LEN);
        assert_eq!(resp_type(&resp), GPU_RESP_OK_DISPLAY_INFO);
        assert_eq!(le_u32(&resp, 24).unwrap(), 0);
        assert_eq!(le_u32(&resp, 28).unwrap(), 0);
        assert_eq!(le_u32(&resp, 32).unwrap(), 1280);
        assert_eq!(le_u32(&resp, 36).unwrap(), 720);
        assert_eq!(le_u32(&resp, 40).unwrap(), 1, "scanout 0 enabled");
        assert_eq!(le_u32(&resp, 44).unwrap(), 0, "scanout 0 flags");
        // Every other scanout entry is disabled.
        for i in 1..GPU_MAX_SCANOUTS {
            assert_eq!(le_u32(&resp, 24 + i * 24 + 16).unwrap(), 0);
        }
        assert_eq!(h.dev.command_count(), 1);
    }

    #[test]
    fn invalid_display_dimensions_are_rejected() {
        assert!(GpuDevice::new(0, 720).is_err());
        assert!(GpuDevice::new(1280, 0).is_err());
        assert!(GpuDevice::new(MAX_RESOURCE_DIMENSION + 1, 1).is_err());
        assert!(GpuDevice::new(16, 16).is_ok());
    }

    #[test]
    fn create_2d_validates_parameters() {
        let mut h = Harness::new(640, 480);
        assert_eq!(
            resp_type(&h.command(&create_2d_request(1, 999, 4, 4))),
            GPU_RESP_ERR_INVALID_PARAMETER,
            "unknown format"
        );
        assert_eq!(
            resp_type(&h.command(&create_2d_request(1, GPU_FORMAT_B8G8R8A8_UNORM, 0, 4))),
            GPU_RESP_ERR_INVALID_PARAMETER,
            "zero width"
        );
        assert_eq!(
            resp_type(&h.command(&create_2d_request(1, GPU_FORMAT_B8G8R8A8_UNORM, 4, 0))),
            GPU_RESP_ERR_INVALID_PARAMETER,
            "zero height"
        );
        assert_eq!(
            resp_type(&h.command(&create_2d_request(
                1,
                GPU_FORMAT_B8G8R8A8_UNORM,
                MAX_RESOURCE_DIMENSION,
                MAX_RESOURCE_DIMENSION
            ))),
            GPU_RESP_ERR_OUT_OF_MEMORY,
            "resource larger than the per-resource cap"
        );
        assert_eq!(
            resp_type(&h.command(&create_2d_request(1, GPU_FORMAT_R8G8B8A8_UNORM, 64, 64))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(h.dev.resource_count(), 1);
        assert_eq!(
            resp_type(&h.command(&create_2d_request(1, GPU_FORMAT_R8G8B8A8_UNORM, 8, 8))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID,
            "duplicate resource id"
        );
    }

    #[test]
    fn truncated_requests_are_rejected() {
        let mut h = Harness::new(320, 240);
        // Too short even for a header: answered with ERR_UNSPEC.
        assert_eq!(resp_type(&h.command(&[1, 2, 3])), GPU_RESP_ERR_UNSPEC);
        // Header-only create_2d: missing fields.
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_CREATE_2D, &[]))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_ATTACH_BACKING, &[0; 8]))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
    }

    #[test]
    fn attach_backing_validates_entries() {
        let mut h = Harness::new(320, 240);
        h.command(&create_2d_request(7, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2));
        // Zero entries.
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(7, &[]))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
        // Backing shorter than the resource.
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(7, &[(PIXELS, 8)]))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
        // Unknown resource.
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(99, &[(PIXELS, 16)]))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        // Valid split backing across two entries.
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(7, &[(PIXELS, 8), (PIXELS + 8, 8)]))),
            GPU_RESP_OK_NODATA
        );
        // Attaching twice is rejected.
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(7, &[(PIXELS, 16)]))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
        // Detach then re-attach succeeds; detaching unknown id fails.
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_DETACH_BACKING, &7u32.to_le_bytes()))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(7, &[(PIXELS, 16)]))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_DETACH_BACKING, &42u32.to_le_bytes()))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        // Transfer after detach is rejected.
        h.command(&ctrl(GPU_CMD_RESOURCE_DETACH_BACKING, &7u32.to_le_bytes()));
        assert_eq!(
            resp_type(&h.command(&transfer_request(7, 0, 0, 2, 2, 0))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
    }

    #[test]
    fn attach_backing_rejects_truncated_entry_list() {
        let mut h = Harness::new(320, 240);
        h.command(&create_2d_request(7, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2));
        let mut body = Vec::new();
        put_u32(&mut body, 7);
        put_u32(&mut body, 2); // claims two entries, only one supplied
        body.extend_from_slice(&PIXELS.to_le_bytes());
        put_u32(&mut body, 16);
        put_u32(&mut body, 0);
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_ATTACH_BACKING, &body))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
    }

    #[test]
    fn upload_scanout_and_flush_produces_rgba_framebuffer() {
        let mut h = Harness::new(1280, 720);
        // 2x2 B8G8R8A8 pixels.
        let pixels = [
            0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0x80, 0x01, 0x02, 0x03, 0x04, 0xFF, 0xFE,
            0xFD, 0xFC,
        ];
        upload(&mut h, 1, GPU_FORMAT_B8G8R8A8_UNORM, 2, 2, &pixels);
        assert!(h.dev.framebuffer().is_none(), "no scanout bound yet");
        assert_eq!(
            resp_type(&h.command(&set_scanout_request(0, 1, 2, 2))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(h.dev.scanout_resource(), Some(1));
        assert_eq!(
            resp_type(&h.command(&flush_request(1, 2, 2))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(h.dev.flush_count(), 1);
        let fb = h.dev.framebuffer().expect("flush builds the framebuffer");
        assert_eq!((fb.width(), fb.height()), (2, 2));
        assert_eq!(
            fb.as_rgba(),
            &[
                0x30, 0x20, 0x10, 0xFF, 0x60, 0x50, 0x40, 0x80, 0x03, 0x02, 0x01, 0x04, 0xFD, 0xFE,
                0xFF, 0xFC
            ]
        );
    }

    #[test]
    fn x8_formats_force_opaque_alpha() {
        let mut h = Harness::new(64, 64);
        // 1x1 R8G8B8X8 with garbage in the X byte.
        upload(&mut h, 3, GPU_FORMAT_R8G8B8X8_UNORM, 1, 1, &[9, 8, 7, 0]);
        h.command(&set_scanout_request(0, 3, 1, 1));
        h.command(&flush_request(3, 1, 1));
        assert_eq!(h.dev.framebuffer().unwrap().as_rgba(), &[9, 8, 7, 255]);
        // 1x1 B8G8R8X8.
        upload(&mut h, 4, GPU_FORMAT_B8G8R8X8_UNORM, 1, 1, &[1, 2, 3, 0]);
        h.command(&set_scanout_request(0, 4, 1, 1));
        h.command(&flush_request(4, 1, 1));
        assert_eq!(h.dev.framebuffer().unwrap().as_rgba(), &[3, 2, 1, 255]);
        // 1x1 A8R8G8B8 (alpha byte first in memory).
        upload(
            &mut h,
            5,
            GPU_FORMAT_A8R8G8B8_UNORM,
            1,
            1,
            &[0x80, 10, 20, 30],
        );
        h.command(&set_scanout_request(0, 5, 1, 1));
        h.command(&flush_request(5, 1, 1));
        assert_eq!(h.dev.framebuffer().unwrap().as_rgba(), &[10, 20, 30, 0x80]);
    }

    #[test]
    fn transfer_respects_rect_and_offset() {
        let mut h = Harness::new(64, 64);
        // 2x2 R8G8B8A8; only pixel (1,1) lives in the guest buffer, at
        // backing offset 12 (the rectangle start).
        let guest = [0u8; 12]
            .iter()
            .chain(&[11, 22, 33, 44])
            .copied()
            .collect::<Vec<_>>();
        h.mem.write_bytes(PIXELS, &guest).unwrap();
        h.command(&create_2d_request(1, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2));
        assert_eq!(
            resp_type(&h.command(&attach_backing_request(1, &[(PIXELS, 16)]))),
            GPU_RESP_OK_NODATA
        );
        assert_eq!(
            resp_type(&h.command(&transfer_request(1, 1, 1, 1, 1, 12))),
            GPU_RESP_OK_NODATA
        );
        h.command(&set_scanout_request(0, 1, 2, 2));
        h.command(&flush_request(1, 2, 2));
        let rgba = h.dev.framebuffer().unwrap().as_rgba();
        assert_eq!(&rgba[..12], &[0u8; 12]);
        assert_eq!(&rgba[12..16], &[11, 22, 33, 44]);
        // A rect starting outside the resource is rejected.
        assert_eq!(
            resp_type(&h.command(&transfer_request(1, 2, 0, 1, 1, 0))),
            GPU_RESP_ERR_INVALID_PARAMETER
        );
        // Rectangles spanning multiple rows read consecutive rows at the
        // resource stride (2 px = 8 bytes), not tightly packed at 4 bytes.
        let rows = [
            0xA1, 0xA2, 0xA3, 0xA4, 0, 0, 0, 0, 0xB1, 0xB2, 0xB3, 0xB4, 0, 0, 0, 0,
        ];
        h.mem.write_bytes(PIXELS, &rows).unwrap();
        assert_eq!(
            resp_type(&h.command(&transfer_request(1, 0, 0, 1, 2, 0))),
            GPU_RESP_OK_NODATA
        );
        h.command(&flush_request(1, 2, 2));
        let rgba = h.dev.framebuffer().unwrap().as_rgba();
        assert_eq!(&rgba[0..4], &[0xA1, 0xA2, 0xA3, 0xA4], "left column row 0");
        assert_eq!(&rgba[8..12], &[0xB1, 0xB2, 0xB3, 0xB4], "left column row 1");
        assert_eq!(&rgba[4..8], &[0u8; 4], "right column untouched");
        assert_eq!(&rgba[12..16], &[11, 22, 33, 44], "bottom-right untouched");
    }

    #[test]
    fn zero_sized_transfer_rect_covers_the_rest_of_the_resource() {
        let mut h = Harness::new(64, 64);
        let pixels = [0xAA; 16];
        upload(&mut h, 1, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2, &pixels);
        // Re-transfer with explicit zero rectangle: the full resource.
        h.command(&transfer_request(1, 0, 0, 0, 0, 0));
        h.command(&set_scanout_request(0, 1, 2, 2));
        h.command(&flush_request(1, 2, 2));
        assert!(
            h.dev
                .framebuffer()
                .unwrap()
                .as_rgba()
                .iter()
                .all(|b| *b == 0xAA)
        );
    }

    #[test]
    fn scanout_and_resource_errors_are_reported() {
        let mut h = Harness::new(64, 64);
        h.command(&create_2d_request(1, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2));
        assert_eq!(
            resp_type(&h.command(&set_scanout_request(1, 1, 2, 2))),
            GPU_RESP_ERR_INVALID_SCANOUT_ID
        );
        assert_eq!(
            resp_type(&h.command(&set_scanout_request(0, 42, 2, 2))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            resp_type(&h.command(&flush_request(42, 2, 2))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_UNREF, &42u32.to_le_bytes()))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_DETACH_BACKING, &42u32.to_le_bytes()))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            resp_type(&h.command(&transfer_request(42, 0, 0, 2, 2, 0))),
            GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_GET_EDID, &[]))),
            GPU_RESP_ERR_UNSPEC
        );
    }

    #[test]
    fn disabling_scanout_and_unref_clear_the_framebuffer() {
        let mut h = Harness::new(64, 64);
        let pixels = [0x55; 16];
        upload(&mut h, 1, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2, &pixels);
        h.command(&set_scanout_request(0, 1, 2, 2));
        h.command(&flush_request(1, 2, 2));
        assert!(h.dev.framebuffer().is_some());
        // resource_id 0 disables the scanout.
        assert_eq!(
            resp_type(&h.command(&set_scanout_request(0, 0, 2, 2))),
            GPU_RESP_OK_NODATA
        );
        assert!(h.dev.scanout_resource().is_none());
        assert!(h.dev.framebuffer().is_none());
        // Re-bind, flush, then unref the bound resource.
        h.command(&set_scanout_request(0, 1, 2, 2));
        h.command(&flush_request(1, 2, 2));
        assert!(h.dev.framebuffer().is_some());
        assert_eq!(
            resp_type(&h.command(&ctrl(GPU_CMD_RESOURCE_UNREF, &1u32.to_le_bytes()))),
            GPU_RESP_OK_NODATA
        );
        assert!(h.dev.scanout_resource().is_none());
        assert!(h.dev.framebuffer().is_none());
        assert_eq!(h.dev.resource_count(), 0);
    }

    #[test]
    fn fence_fields_are_echoed_only_when_requested() {
        let mut h = Harness::new(64, 64);
        let mut req = ctrl(GPU_CMD_GET_DISPLAY_INFO, &[]);
        req[4..8].copy_from_slice(&(FLAG_FENCE | FLAG_INFO_RING_IDX).to_le_bytes());
        req[8..16].copy_from_slice(&0xDEAD_BEEF_u64.to_le_bytes());
        req[16..20].copy_from_slice(&7u32.to_le_bytes());
        req[20] = 3;
        let resp = h.command(&req);
        assert_eq!(le_u32(&resp, 4).unwrap(), FLAG_FENCE | FLAG_INFO_RING_IDX);
        assert_eq!(le_u64(&resp, 8).unwrap(), 0xDEAD_BEEF);
        assert_eq!(le_u32(&resp, 16).unwrap(), 7);
        assert_eq!(resp[20], 3);
        // Without the fence flag the fence id is not echoed and flags are 0.
        let mut plain = ctrl(GPU_CMD_GET_DISPLAY_INFO, &[]);
        plain[8..16].copy_from_slice(&99u64.to_le_bytes());
        let resp = h.command(&plain);
        assert_eq!(le_u32(&resp, 4).unwrap(), 0);
        assert_eq!(le_u64(&resp, 8).unwrap(), 0);
    }

    #[test]
    fn cursor_queue_consumes_commands_without_responses() {
        let mut h = Harness::new(64, 64);
        let mut req = ctrl(GPU_CMD_MOVE_CURSOR, &[0; 32]);
        req.truncate(56);
        let resp = h.submit(1, &req, 0);
        assert!(resp.is_empty(), "cursor commands have no response buffer");
        assert_eq!(h.dev.command_count(), 1);
    }

    #[test]
    fn config_space_reports_one_scanout_and_no_capsets() {
        let h = Harness::new(800, 600);
        let mut config = [0u8; CONFIG_LEN];
        h.dev.read_config(0, &mut config).unwrap();
        assert_eq!(&config[0..4], &0u32.to_le_bytes(), "events_read");
        assert_eq!(&config[8..12], &1u32.to_le_bytes(), "num_scanouts");
        assert_eq!(&config[12..16], &0u32.to_le_bytes(), "num_capsets");
        let mut one = [0u8; 4];
        h.dev.read_config(8, &mut one).unwrap();
        assert_eq!(one, 1u32.to_le_bytes());
        let mut beyond = [0u8; 4];
        assert!(h.dev.read_config(14, &mut beyond).is_err());
        assert!(h.dev.read_config(16, &mut beyond).is_err());
    }

    #[test]
    fn config_writes_accept_only_events_clear_and_reset_drops_state() {
        let mut h = Harness::new(64, 64);
        let mut dev = GpuDevice::new(64, 64).unwrap();
        assert!(dev.write_config(4, &1u32.to_le_bytes()).is_ok());
        assert!(dev.write_config(0, &1u32.to_le_bytes()).is_err());
        assert!(dev.write_config(12, &1u32.to_le_bytes()).is_err());
        assert!(dev.write_config(14, &[0u8; 4]).is_err());

        let pixels = [0x77; 16];
        upload(&mut h, 1, GPU_FORMAT_R8G8B8A8_UNORM, 2, 2, &pixels);
        h.command(&set_scanout_request(0, 1, 2, 2));
        h.command(&flush_request(1, 2, 2));
        VirtioDevice::reset(&mut h.dev);
        assert_eq!(h.dev.resource_count(), 0);
        assert!(h.dev.framebuffer().is_none());
        assert!(h.dev.scanout_resource().is_none());
        assert!(!h.dev.queues()[0].is_ready());
        // Counters survive reset.
        assert!(h.dev.flush_count() >= 1);
    }

    #[test]
    fn device_type_and_features_match_virtio_gpu_2d() {
        let dev = GpuDevice::new(64, 64).unwrap();
        assert_eq!(dev.device_type(), 16);
        assert_eq!(dev.device_features(), VIRTIO_F_VERSION_1);
        assert_eq!(dev.queue_count(), 2);
    }
}
