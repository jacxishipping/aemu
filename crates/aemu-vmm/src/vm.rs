use crate::boot::{configure_boot_vcpu, cpuid_entry_limit};
use crate::bus::{MMIO_SLOT_SIZE, MemoryGuestMem, MmioBus, slot_base, slot_irq};
use crate::config::VmConfig;
use crate::error::{kvm_error, kvm_setup_error};
use crate::loader::{BootImage, load_guest};
use crate::memory::{GuestMemory, host_base_address, map_guest_memory};
use crate::net::UserNetBackend;
use crate::uart::{SerialOutput, UART_BASE, UART_IRQ, UART_LEN, Uart16550};
use aemu_core::{AemuError, Result};
use aemu_fw::{Firmware, FirmwareConfig};
use aemu_virtio::net::NetDevice;
use aemu_virtio::{BlockDevice, ConsoleDevice, FileDisk, GpuDevice, InputDevice};
use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY, kvm_pit_config, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const KVM_TSS_ADDRESS: usize = 0xfffb_d000;
const ISA_DEBUG_EXIT_PORT: u16 = 0x501;
const I8042_COMMAND_PORT: u16 = 0x64;
const I8042_RESET_COMMAND: u8 = 0xfe;
const RESET_CONTROL_PORT: u16 = 0xcf9;
const QEMU_DEBUG_POWEROFF_PORT: u16 = 0x604;
const QEMU_DEBUG_POWEROFF_VALUE: u8 = 0x34;
/// MMIO slot carrying the optional virtio-blk disk.
pub const BLOCK_MMIO_SLOT: usize = 0;
/// MMIO slot carrying the optional virtio-console device.
pub const CONSOLE_MMIO_SLOT: usize = 1;
/// MMIO slot carrying the optional virtio-gpu device.
pub const GPU_MMIO_SLOT: usize = 2;
/// MMIO slot carrying the optional virtio-input device.
pub const INPUT_MMIO_SLOT: usize = 3;
/// MMIO slot carrying the optional virtio-net device.
pub const NET_MMIO_SLOT: usize = 4;
/// Scanout width/height of the native virtio-gpu and virtio-input devices.
pub const DISPLAY_WIDTH: u32 = 720;
/// Scanout height of the native virtio-gpu and virtio-input devices.
pub const DISPLAY_HEIGHT: u32 = 1280;
/// Retained virtio-console output, in bytes.
const VIRTIO_CONSOLE_CAPTURE_LIMIT: usize = 1024 * 1024;
/// MTU advertised by the native virtio-net device.
const NET_DEVICE_MTU: u16 = 1500;

/// Why the vCPU loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum VmExitReason {
    /// Guest requested a hard reset through the i8042 or port 0xcf9.
    Reset,
    /// Guest powered off (triple fault, debug poweroff port, or KVM shutdown).
    Shutdown,
    /// Guest wrote to the QEMU `isa-debug-exit` port (0x501).
    DebugExit { value: u8 },
    /// A host caller asked the VM to stop.
    Stopped,
    /// The boot timeout elapsed before the guest stopped itself.
    Timeout,
}

impl VmExitReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::Shutdown => "shutdown",
            Self::DebugExit { .. } => "debug_exit",
            Self::Stopped => "stopped",
            Self::Timeout => "timeout",
        }
    }
}

/// Result of running a native VM until it exits or the timeout expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootOutcome {
    pub exit_reason: VmExitReason,
    /// Captured serial console text (lossy UTF-8).
    pub serial: String,
    pub serial_bytes: u64,
    /// Captured virtio-console host output (empty when no console is attached).
    #[serde(default)]
    pub virtio_console: String,
    pub elapsed_ms: u64,
}

/// Static description of a prepared native VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeVmInfo {
    pub memory_bytes: u64,
    pub requested_cpus: u8,
    pub active_cpus: u8,
    pub kernel_load: u64,
    pub entry: u64,
    pub boot_end: u64,
    pub initrd: Option<(u64, u64)>,
}

/// Host-side handle used to interrupt a running native VM.
///
/// `request_stop` is safe to call from any thread. It sets a flag and sends a
/// no-op signal to the vCPU thread so a blocking `KVM_RUN` returns `EINTR`.
#[derive(Clone)]
pub struct VmControl {
    stop: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread_id: Arc<AtomicU64>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl VmControl {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            timed_out: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
            thread_id: Arc::new(AtomicU64::new(0)),
            done: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    /// Ask the VM to stop. Idempotent; does not block.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.signal_vcpu_thread();
    }

    /// True after the run loop has returned.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Block until the VM finishes or `timeout` elapses. Returns true if done.
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.done;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    fn signal_vcpu_thread(&self) {
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: `tid` was obtained from `pthread_self` in the vCPU
            // thread and is only used for `pthread_kill`; ESRCH is harmless.
            // SIGUSR1 has a process-wide no-op handler installed once in
            // `NativeVm::boot`, and pthread_kill targets only that thread.
            unsafe {
                libc::pthread_kill(tid as libc::pthread_t, libc::SIGUSR1);
            }
        }
    }

    fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
        self.thread_id.store(0, Ordering::Release);
        let (lock, cv) = &*self.done;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cv.notify_all();
    }
}

/// Pure-Rust KVM x86_64 microVM with a 16550 COM1 console.
///
/// Construction loads the kernel, initrd and boot zero page into anonymous
/// guest RAM and creates the KVM memory slot, irqchip, PIT and boot vCPU. It
/// performs no GPU calls. Call [`NativeVm::boot`] to enter the run loop.
pub struct NativeVm {
    config: VmConfig,
    vm_fd: VmFd,
    memory: Arc<GuestMemory>,
    image: BootImage,
    serial: Arc<SerialOutput>,
    vcpu: Option<VcpuFd>,
    control: VmControl,
    bus: MmioBus,
    firmware: Option<Firmware>,
}

impl NativeVm {
    /// Validate the config, load guest images and prepare KVM objects.
    ///
    /// Returns `AemuError::Unavailable` when `/dev/kvm` cannot be opened, and
    /// `InvalidInput` for malformed images or configuration.
    pub fn new(config: VmConfig) -> Result<Self> {
        config.validate()?;
        let kernel_path = config
            .kernel
            .as_ref()
            .ok_or_else(|| AemuError::InvalidInput("kernel path is required".to_string()))?;
        let kernel = read_image(kernel_path, "kernel")?;
        let initrd = match config.initrd.as_ref() {
            Some(path) => Some(read_image(path, "initrd")?),
            None => None,
        };

        let mut bus = MmioBus::new();
        if let Some(path) = config.virtio_blk.as_deref() {
            let disk = FileDisk::open(path)?;
            let block = BlockDevice::new(Box::new(disk))?;
            bus.attach_block(BLOCK_MMIO_SLOT, block)?;
        }
        if config.virtio_console {
            let console = ConsoleDevice::new(VIRTIO_CONSOLE_CAPTURE_LIMIT);
            bus.attach_console(CONSOLE_MMIO_SLOT, console)?;
        }
        if config.virtio_gpu {
            let gpu = GpuDevice::new(DISPLAY_WIDTH, DISPLAY_HEIGHT)?;
            bus.attach_gpu(GPU_MMIO_SLOT, gpu)?;
        }
        if config.virtio_input {
            let input = InputDevice::new(DISPLAY_WIDTH, DISPLAY_HEIGHT)?;
            bus.attach_input(INPUT_MMIO_SLOT, input)?;
        }
        if let Some(net_config) = config.virtio_net.clone() {
            let backend = UserNetBackend::new(net_config.into());
            let mac = backend.mac();
            let mtu = NET_DEVICE_MTU;
            let net = NetDevice::new(mac, mtu, backend);
            bus.attach_net(NET_MMIO_SLOT, net)?;
        }
        // With ACPI the DSDT describes every attached virtio-mmio slot, so the
        // legacy `virtio_mmio.device=` command line hints are not appended
        // (they would register duplicate platform devices for the same slot).
        let cmdline = effective_cmdline(&config.cmdline, &bus, config.acpi);
        if !bus.attached_slots().is_empty() {
            info!(slots = ?bus.attached_slots(), "virtio-mmio devices attached");
        }

        // Only the BSP is run by this VMM, so the MADT describes one CPU
        // regardless of the requested `cpus` count until AP bring-up lands.
        let firmware = build_firmware(&bus, config.acpi)?;
        let rsdp_addr = firmware.as_ref().map(Firmware::rsdp_address);

        let memory = Arc::new(map_guest_memory(config.memory_mb)?);
        let image = load_guest(&memory, &kernel, initrd.as_deref(), &cmdline, rsdp_addr)?;
        if let Some(firmware) = firmware.as_ref() {
            write_firmware(&memory, firmware)?;
            let layout = firmware.layout();
            info!(
                rsdp = format_args!("0x{:x}", layout.rsdp),
                xsdt = format_args!("0x{:x}", layout.xsdt),
                fadt = format_args!("0x{:x}", layout.fadt),
                madt = format_args!("0x{:x}", layout.madt),
                dsdt = format_args!("0x{:x}", layout.dsdt),
                slots = bus.attached_slots().len(),
                "ACPI tables loaded"
            );
        }
        info!(
            kernel_load = format_args!("0x{:x}", image.kernel_load),
            entry = format_args!("0x{:x}", image.entry),
            boot_end = format_args!("0x{:x}", image.boot_end),
            initrd = ?image.initrd,
            "native guest images loaded"
        );

        let kvm = Kvm::new().map_err(|err| {
            AemuError::Unavailable(format!("KVM is unavailable (cannot open /dev/kvm): {err}"))
        })?;
        let vm_fd = kvm
            .create_vm()
            .map_err(|err| kvm_setup_error("KVM_CREATE_VM", err))?;
        vm_fd
            .set_tss_address(KVM_TSS_ADDRESS)
            .map_err(|err| kvm_setup_error("KVM_SET_TSS_ADDR", err))?;
        vm_fd
            .create_irq_chip()
            .map_err(|err| kvm_setup_error("KVM_CREATE_IRQCHIP", err))?;
        let pit_config = kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        };
        vm_fd
            .create_pit2(pit_config)
            .map_err(|err| kvm_setup_error("KVM_CREATE_PIT2", err))?;

        let host_addr = host_base_address(&memory)?;
        let memory_size = u64::from(config.memory_mb) * 1024 * 1024;
        let region = kvm_userspace_memory_region {
            slot: 0,
            guest_phys_addr: 0,
            memory_size,
            userspace_addr: host_addr,
            flags: 0,
        };
        // SAFETY: `userspace_addr` is the base of `memory`'s mmap region,
        // `memory_size` is exactly that region's length, and `memory` is kept
        // alive in `self` for as long as the VM fd exists. KVM only reads this
        // host range while processing vCPU ioctls on the VM.
        unsafe {
            vm_fd
                .set_user_memory_region(region)
                .map_err(|err| kvm_setup_error("KVM_SET_USER_MEMORY_REGION", err))?;
        }

        let cpuid = kvm
            .get_supported_cpuid(cpuid_entry_limit().min(KVM_MAX_CPUID_ENTRIES))
            .map_err(|err| kvm_setup_error("KVM_GET_SUPPORTED_CPUID", err))?;
        let vcpu = vm_fd
            .create_vcpu(0)
            .map_err(|err| kvm_setup_error("KVM_CREATE_VCPU", err))?;
        configure_boot_vcpu(&vcpu, &cpuid, &memory, &image)?;

        let serial = Arc::new(SerialOutput::new(config.serial_capture_limit));
        Ok(Self {
            config,
            vm_fd,
            memory,
            image,
            serial,
            vcpu: Some(vcpu),
            control: VmControl::new(),
            bus,
            firmware,
        })
    }

    /// Build from the shared instance spec.
    pub fn from_instance_spec(spec: &aemu_core::InstanceSpec) -> Result<Self> {
        Self::new(VmConfig::from_instance_spec(spec)?)
    }

    /// A handle for stopping or awaiting this VM from another thread.
    pub fn control(&self) -> VmControl {
        self.control.clone()
    }

    /// Shared bounded serial sink (live console output).
    pub fn serial_output(&self) -> Arc<SerialOutput> {
        Arc::clone(&self.serial)
    }

    /// Static information about the loaded VM.
    pub fn info(&self) -> NativeVmInfo {
        NativeVmInfo {
            memory_bytes: u64::from(self.config.memory_mb) * 1024 * 1024,
            requested_cpus: self.config.cpus,
            // Only the BSP runs until the ACPI/MP-table AP bring-up lands.
            active_cpus: 1,
            kernel_load: self.image.kernel_load,
            entry: self.image.entry,
            boot_end: self.image.boot_end,
            initrd: self.image.initrd,
        }
    }

    /// Direct reference to guest RAM for diagnostics and tests.
    pub fn memory(&self) -> &GuestMemory {
        &self.memory
    }

    /// Attached virtio-mmio devices, for diagnostics and tests.
    pub fn bus(&self) -> &MmioBus {
        &self.bus
    }

    /// Mutable access to the platform MMIO bus (queue input, inject events).
    pub fn bus_mut(&mut self) -> &mut MmioBus {
        &mut self.bus
    }

    /// Snapshot of scanout 0 as `(width, height, RGBA8888 pixels)`.
    ///
    /// Returns `None` when no virtio-gpu is attached or the guest has not yet
    /// bound and flushed a scanout resource.
    pub fn screenshot_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        let fb = self
            .bus
            .gpu(GPU_MMIO_SLOT)
            .and_then(GpuDevice::framebuffer)?;
        Some((fb.width(), fb.height(), fb.as_rgba().to_vec()))
    }

    /// The attached virtio-input device, if configured.
    pub fn input_device(&self) -> Option<&InputDevice> {
        self.bus.input(INPUT_MMIO_SLOT)
    }

    /// Mutable access to the attached virtio-input device for host input
    /// injection (`queue_key`, `queue_pointer`, `queue_tap`, ...).
    pub fn input_device_mut(&mut self) -> Option<&mut InputDevice> {
        self.bus.input_mut(INPUT_MMIO_SLOT)
    }

    /// The attached virtio-net device, if configured.
    pub fn net_device(&self) -> Option<&NetDevice<UserNetBackend>> {
        self.bus.net(NET_MMIO_SLOT)
    }

    /// Mutable access to the attached virtio-net device.
    pub fn net_device_mut(&mut self) -> Option<&mut NetDevice<UserNetBackend>> {
        self.bus.net_mut(NET_MMIO_SLOT)
    }

    /// The ACPI tables installed in guest memory, when ACPI is enabled.
    pub fn firmware(&self) -> Option<&Firmware> {
        self.firmware.as_ref()
    }

    /// Run the boot vCPU until guest reset/shutdown, an external stop, or the
    /// boot timeout. `timeout == Duration::ZERO` waits indefinitely.
    ///
    /// This call blocks the current thread and consumes the VM: each `KVM_RUN`
    /// loop owns the vCPU fd, and restarting requires a new `NativeVm`.
    pub fn boot(mut self, timeout: Duration) -> Result<BootOutcome> {
        install_signal_handler();
        let vcpu = self
            .vcpu
            .take()
            .ok_or_else(|| AemuError::Conflict("native VM was already booted".to_string()))?;
        let started = Instant::now();
        let ctl = self.control.clone();

        let tid = current_thread_id();
        ctl.thread_id.store(tid, Ordering::Release);
        if ctl.stop.load(Ordering::Acquire) {
            ctl.signal_vcpu_thread();
        }
        if !timeout.is_zero() {
            spawn_watchdog(ctl.clone(), timeout);
        }
        if self.bus.net(NET_MMIO_SLOT).is_some() {
            spawn_net_pump(ctl.clone());
        }

        let result = self.run_vcpu(vcpu);
        ctl.mark_finished();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(exit_reason) => {
                info!(?exit_reason, elapsed_ms, "native VM stopped");
                Ok(BootOutcome {
                    exit_reason,
                    serial: self.serial.snapshot(),
                    serial_bytes: self.serial.total_bytes(),
                    virtio_console: self
                        .bus
                        .device(CONSOLE_MMIO_SLOT)
                        .and_then(|device| device.console())
                        .map(ConsoleDevice::output)
                        .unwrap_or_default(),
                    elapsed_ms,
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Poll the user-mode network stack for host-originated frames and
    /// deliver them into the guest receive queue. Called whenever the vCPU
    /// thread is woken by the net pump thread (or any other signal).
    fn pump_net(&mut self, applied_mmio_irq: &mut u32) -> Result<()> {
        if self.bus.net(NET_MMIO_SLOT).is_none() {
            return Ok(());
        }
        let mem = MemoryGuestMem::new(&self.memory);
        if self.bus.poll_net_rx(NET_MMIO_SLOT, &mem)? > 0 {
            sync_mmio_irqs(&self.vm_fd, &self.bus, applied_mmio_irq)?;
        }
        Ok(())
    }

    fn run_vcpu(&mut self, mut vcpu: VcpuFd) -> Result<VmExitReason> {
        let mut uart = Uart16550::new();
        let mut applied_irq = false;
        let mut applied_mmio_irq: u32 = 0;
        let mut unknown_reads = 0u64;
        let mut unknown_writes = 0u64;
        debug_assert_eq!(cpuid_entry_limit(), KVM_MAX_CPUID_ENTRIES);

        loop {
            if self.control.stop.load(Ordering::Acquire) {
                debug!(unknown_reads, unknown_writes, "native VM stop requested");
                return Ok(if self.control.timed_out.load(Ordering::Acquire) {
                    VmExitReason::Timeout
                } else {
                    VmExitReason::Stopped
                });
            }

            let exit = match vcpu.run() {
                Ok(exit) => exit,
                Err(err) if err.errno() == libc::EINTR => {
                    self.pump_net(&mut applied_mmio_irq)?;
                    continue;
                }
                Err(err) => {
                    return Err(AemuError::Backend(format!(
                        "KVM_RUN failed (errno {}): {err}",
                        err.errno()
                    )));
                }
            };

            match exit {
                VcpuExit::IoIn(port, data) => {
                    // An I/O exit describes one register access: `port` is the
                    // base port and `data` is that access's width (1/2/4/8
                    // bytes). Multi-byte writes to 0xcf8 are not writes to
                    // 0xcf9, so never treat data bytes as adjacent ports.
                    if let Some(first) = data.first_mut() {
                        if is_uart_port(port) {
                            *first = uart.read(port - UART_BASE);
                            sync_irq(&self.vm_fd, &mut applied_irq, &uart)?;
                            data[1..].fill(0);
                        } else {
                            *first = default_io_read(port);
                            data[1..].fill(0xff);
                            if port != 0x80 {
                                unknown_reads = unknown_reads.saturating_add(1);
                            }
                        }
                    }
                }
                VcpuExit::IoOut(port, data) => {
                    let Some(&value) = data.first() else {
                        continue;
                    };
                    if is_uart_port(port) {
                        let serial = &self.serial;
                        let mut tx = |byte: u8| serial.push(&[byte]);
                        uart.write(port - UART_BASE, value, &mut tx);
                        sync_irq(&self.vm_fd, &mut applied_irq, &uart)?;
                    } else {
                        match port {
                            I8042_COMMAND_PORT if value == I8042_RESET_COMMAND => {
                                debug!("guest reset via i8042");
                                return Ok(VmExitReason::Reset);
                            }
                            RESET_CONTROL_PORT if value & 0x06 == 0x06 => {
                                debug!("guest reset via 0xcf9");
                                return Ok(VmExitReason::Reset);
                            }
                            ISA_DEBUG_EXIT_PORT => {
                                return Ok(VmExitReason::DebugExit { value });
                            }
                            QEMU_DEBUG_POWEROFF_PORT if is_acpi_s5_sleep(data) => {
                                debug!("guest poweroff via ACPI PM1a SLP_EN");
                                return Ok(VmExitReason::Shutdown);
                            }
                            QEMU_DEBUG_POWEROFF_PORT if value == QEMU_DEBUG_POWEROFF_VALUE => {
                                return Ok(VmExitReason::Shutdown);
                            }
                            0x80 => {}
                            _ => {
                                unknown_writes = unknown_writes.saturating_add(1);
                            }
                        }
                    }
                }
                VcpuExit::MmioRead(addr, data) => {
                    self.bus.read(addr, data);
                }
                VcpuExit::MmioWrite(addr, data) => {
                    let mem = MemoryGuestMem::new(&self.memory);
                    self.bus.write(addr, data, &mem);
                    sync_mmio_irqs(&self.vm_fd, &self.bus, &mut applied_mmio_irq)?;
                }
                VcpuExit::Hlt | VcpuExit::IrqWindowOpen | VcpuExit::Intr => continue,
                VcpuExit::Shutdown => return Ok(VmExitReason::Shutdown),
                VcpuExit::Debug(_) => continue,
                VcpuExit::FailEntry(reason, cpu) => {
                    return Err(AemuError::Backend(format!(
                        "KVM entry failed on vCPU {cpu}: {reason:#x}"
                    )));
                }
                VcpuExit::InternalError => {
                    return Err(AemuError::Backend(
                        "KVM internal error while running vCPU".to_string(),
                    ));
                }
                other => {
                    return Err(AemuError::Backend(format!("unhandled KVM exit: {other:?}")));
                }
            }
        }
    }
}

fn read_image(path: &Path, what: &str) -> Result<Vec<u8>> {
    fs::read(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            AemuError::NotFound(format!("{what} image not found: {}", path.display()))
        }
        _ => AemuError::InvalidInput(format!(
            "cannot read {what} image {}: {err}",
            path.display()
        )),
    })
}

fn is_uart_port(port: u16) -> bool {
    (UART_BASE..UART_BASE + UART_LEN).contains(&port)
}

fn default_io_read(port: u16) -> u8 {
    match port {
        // i8042 status: output buffer empty, input buffer empty.
        0x64 => 0x00,
        // Fast A20 gate is already enabled in long mode.
        0x92 => 0x02,
        _ => 0xff,
    }
}

fn sync_irq(vm_fd: &VmFd, applied: &mut bool, uart: &Uart16550) -> Result<()> {
    let want = uart.irq_level();
    if want != *applied {
        vm_fd
            .set_irq_line(UART_IRQ, want)
            .map_err(|err| kvm_error("KVM_IRQ_LINE", err))?;
        *applied = want;
    }
    Ok(())
}

/// Drive each attached slot's GSI to match the transport interrupt status.
fn sync_mmio_irqs(vm_fd: &VmFd, bus: &MmioBus, applied: &mut u32) -> Result<()> {
    let want = bus.irq_bitmap();
    let changed = want ^ *applied;
    if changed == 0 {
        return Ok(());
    }
    for slot in 0..crate::bus::MMIO_MAX_SLOTS {
        let bit = 1u32 << slot;
        if changed & bit == 0 {
            continue;
        }
        let level = want & bit != 0;
        let Some(irq) = slot_irq(slot) else {
            continue;
        };
        vm_fd
            .set_irq_line(irq, level)
            .map_err(|err| kvm_error("KVM_IRQ_LINE", err))?;
    }
    *applied = want;
    Ok(())
}

/// Build the ACPI discovery tables for the current platform when enabled.
///
/// The DSDT gets one `LNRO0005` device per attached virtio-mmio slot with
/// the slot's MMIO window and legacy-routed GSI (5, 6, 7, 10..13, 15). The
/// tables always advertise one CPU because only the BSP runs.
fn build_firmware(bus: &MmioBus, enabled: bool) -> Result<Option<Firmware>> {
    if !enabled {
        return Ok(None);
    }
    let devices = bus.attached_slots().into_iter().filter_map(|slot| {
        let (Some(base), Some(irq)) = (slot_base(slot), slot_irq(slot)) else {
            return None;
        };
        Some((base, irq))
    });
    let mut config = FirmwareConfig::default().with_cpus(1);
    config.devices = devices.collect();
    Firmware::build(config).map(Some)
}

/// Copy every ACPI table blob into guest RAM.
fn write_firmware(memory: &GuestMemory, firmware: &Firmware) -> Result<()> {
    use vm_memory::Bytes as _;
    for (gpa, bytes) in firmware.blobs() {
        memory
            .write_slice(bytes, vm_memory::GuestAddress(*gpa))
            .map_err(|err| {
                AemuError::Backend(format!("failed to write ACPI table at 0x{gpa:x}: {err:?}"))
            })?;
    }
    Ok(())
}

/// Append a `virtio_mmio.device=` command line entry for every attached slot
/// the line does not already describe. Linux turns each entry into a platform
/// device. This is the legacy discovery path used when `acpi` is disabled;
/// with ACPI enabled the DSDT describes the same slots instead.
fn effective_cmdline(cmdline: &str, bus: &MmioBus, acpi: bool) -> String {
    let mut line = cmdline.trim_end().to_string();
    if acpi {
        return line;
    }
    for slot in bus.attached_slots() {
        let (Some(base), Some(irq)) = (slot_base(slot), slot_irq(slot)) else {
            continue;
        };
        let base_text = format!("0x{base:x}");
        if line.to_ascii_lowercase().contains(&base_text) {
            continue;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!(
            "virtio_mmio.device=0x{MMIO_SLOT_SIZE:x}@0x{base:x}:{irq}"
        ));
    }
    line
}

/// ACPI PM1a control write that enters S5: `SLP_EN` (bit 13) set with
/// `SLP_TYP` (bits 10..12) equal to 0, the type the DSDT's `_S5` names.
fn is_acpi_s5_sleep(data: &[u8]) -> bool {
    data.len() >= 2 && (u16::from_le_bytes([data[0], data[1]]) & 0x3c00) == 0x2000
}

fn spawn_watchdog(ctl: VmControl, timeout: Duration) {
    // Detached: it checks the finished flag at short intervals and exits soon
    // after the vCPU loop completes, so a long boot timeout never blocks drop.
    thread::spawn(move || {
        let deadline = Instant::now() + timeout;
        loop {
            if ctl.finished.load(Ordering::Acquire) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                ctl.timed_out.store(true, Ordering::Release);
                ctl.stop.store(true, Ordering::Release);
                ctl.signal_vcpu_thread();
                return;
            }
            thread::sleep((deadline - now).min(Duration::from_millis(5)));
        }
    });
}

fn spawn_net_pump(ctl: VmControl) {
    // Detached: wakes the vCPU thread every couple of milliseconds so the run
    // loop can advance the user-mode network stack, deliver host-originated
    // frames (ARP replies, DHCP offers, TCP responses) to the guest and raise
    // the virtio-net interrupt. It exits once the vCPU loop has finished.
    thread::spawn(move || {
        while !ctl.finished.load(Ordering::Acquire) {
            ctl.signal_vcpu_thread();
            thread::sleep(Duration::from_millis(2));
        }
    });
}

static SIGNAL_HANDLER: Once = Once::new();

extern "C" fn sigusr1_noop(_signal: libc::c_int) {}

fn install_signal_handler() {
    SIGNAL_HANDLER.call_once(|| {
        // SAFETY: `sigaction` is initialized to zero, the handler is an
        // async-signal-safe no-op, and SIGUSR1 is reserved for interrupting
        // our own vCPU thread's blocking KVM_RUN. This runs once per process.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = sigusr1_noop as *const () as usize;
            action.sa_flags = 0;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
                warn!("failed to install SIGUSR1 handler; external stop may be delayed");
            }
        }
    });
}

fn current_thread_id() -> u64 {
    // SAFETY: pthread_self has no preconditions and returns the calling
    // thread's identifier; it is only used as an opaque value for pthread_kill.
    unsafe { libc::pthread_self() as u64 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_CMDLINE;
    use vm_memory::Bytes as _;

    #[test]
    fn config_validation_rejects_missing_kernel() {
        let err = NativeVm::new(VmConfig::default()).err().unwrap();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn config_from_spec_requires_kernel() {
        let spec = aemu_core::InstanceSpec::default();
        let err = VmConfig::from_instance_spec(&spec).err().unwrap();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn cmdline_appends_virtio_mmio_entries_for_attached_slots() {
        let mut bus = MmioBus::new();
        assert_eq!(
            effective_cmdline("console=ttyS0", &bus, false),
            "console=ttyS0"
        );
        bus.attach_console(CONSOLE_MMIO_SLOT, ConsoleDevice::new(16))
            .unwrap();
        assert_eq!(
            effective_cmdline("console=ttyS0", &bus, false),
            "console=ttyS0 virtio_mmio.device=0x1000@0xd0001000:6"
        );
        // A line that already names the slot base is left untouched.
        let existing = "console=ttyS0 virtio_mmio.device=0x1000@0xd0001000:6";
        assert_eq!(effective_cmdline(existing, &bus, false), existing);
        // With ACPI discovery the DSDT describes the slots: no hints appended.
        assert_eq!(
            effective_cmdline("console=ttyS0", &bus, true),
            "console=ttyS0"
        );
    }

    #[test]
    fn firmware_tables_describe_attached_slots() {
        let bus = MmioBus::new();
        assert!(build_firmware(&bus, false).unwrap().is_none());
        let firmware = build_firmware(&bus, true).unwrap().unwrap();
        assert_eq!(firmware.rsdp_address(), 0xe_0000);
        assert_eq!(
            aemu_fw::dsdt::parse_devices(firmware.table(b"DSDT").unwrap())
                .unwrap()
                .len(),
            0
        );

        let mut bus = MmioBus::new();
        bus.attach_console(CONSOLE_MMIO_SLOT, ConsoleDevice::new(16))
            .unwrap();
        let firmware = build_firmware(&bus, true).unwrap().unwrap();
        let devices = aemu_fw::dsdt::parse_devices(firmware.table(b"DSDT").unwrap()).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            u64::from(devices[0].base),
            slot_base(CONSOLE_MMIO_SLOT).unwrap()
        );
        assert_eq!(devices[0].size, MMIO_SLOT_SIZE as u32);
        assert_eq!(devices[0].irq, slot_irq(CONSOLE_MMIO_SLOT).unwrap());
        assert_eq!(devices[0].hid, aemu_fw::VIRTIO_MMIO_HID);
    }

    #[test]
    fn firmware_tables_describe_gpu_and_input_slots() {
        let mut bus = MmioBus::new();
        bus.attach_gpu(GPU_MMIO_SLOT, GpuDevice::new(720, 1280).unwrap())
            .unwrap();
        bus.attach_input(INPUT_MMIO_SLOT, InputDevice::new(720, 1280).unwrap())
            .unwrap();
        assert_eq!(bus.attached_slots(), vec![GPU_MMIO_SLOT, INPUT_MMIO_SLOT]);
        assert_eq!(GPU_MMIO_SLOT, 2);
        assert_eq!(INPUT_MMIO_SLOT, 3);
        assert_eq!(NET_MMIO_SLOT, 4);
        let firmware = build_firmware(&bus, true).unwrap().unwrap();
        let devices = aemu_fw::dsdt::parse_devices(firmware.table(b"DSDT").unwrap()).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(u64::from(devices[0].base), slot_base(2).unwrap());
        assert_eq!(devices[0].irq, slot_irq(2).unwrap());
        assert_eq!(u64::from(devices[1].base), slot_base(3).unwrap());
        assert_eq!(devices[1].irq, slot_irq(3).unwrap());
        // Legacy command-line hints use the same slots when ACPI is off.
        let line = effective_cmdline("console=ttyS0", &bus, false);
        assert!(line.contains("0x1000@0xd0002000:7"));
        assert!(line.contains("0x1000@0xd0003000:10"));
    }

    #[test]
    fn acpi_s5_sleep_detection() {
        assert!(is_acpi_s5_sleep(&0x2000u16.to_le_bytes())); // SLP_TYP 0, SLP_EN
        assert!(!is_acpi_s5_sleep(&0x2400u16.to_le_bytes())); // SLP_TYP 1
        assert!(!is_acpi_s5_sleep(&[0x00])); // byte write to 0x604
        assert!(!is_acpi_s5_sleep(&0x34u16.to_le_bytes()));
    }

    #[test]
    fn firmware_is_written_into_guest_memory() {
        let mem = map_guest_memory(32).unwrap();
        let mut bus = MmioBus::new();
        bus.attach_console(CONSOLE_MMIO_SLOT, ConsoleDevice::new(16))
            .unwrap();
        let firmware = build_firmware(&bus, true).unwrap().unwrap();
        write_firmware(&mem, &firmware).unwrap();
        let mut rsdp = vec![0u8; aemu_fw::RSDP_LEN];
        mem.read_slice(&mut rsdp, vm_memory::GuestAddress(0xe_0000))
            .unwrap();
        assert_eq!(&rsdp[..8], b"RSD PTR ");
        let mut dsdt = vec![0u8; firmware.table(b"DSDT").unwrap().len()];
        mem.read_slice(&mut dsdt, vm_memory::GuestAddress(firmware.layout().dsdt))
            .unwrap();
        assert_eq!(&dsdt[..4], b"DSDT");
    }

    #[test]
    fn second_attach_to_the_same_slot_conflicts() {
        let mut bus = MmioBus::new();
        assert!(
            bus.attach_console(CONSOLE_MMIO_SLOT, ConsoleDevice::new(16))
                .is_ok()
        );
        let err = bus
            .attach_console(CONSOLE_MMIO_SLOT, ConsoleDevice::new(16))
            .err()
            .unwrap();
        assert_eq!(err.code(), "conflict");
    }

    #[test]
    fn vm_control_wait_and_stop_are_safe_without_vm() {
        let ctl = VmControl::new();
        assert!(!ctl.is_finished());
        let ctl2 = ctl.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            ctl2.request_stop();
            ctl2.mark_finished();
        });
        assert!(ctl.wait_finished(Duration::from_millis(500)));
        assert!(ctl.is_finished());
        assert_eq!(
            DEFAULT_CMDLINE,
            "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 panic=-1"
        );
    }
}
