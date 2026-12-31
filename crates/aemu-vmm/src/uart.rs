use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// UART register offsets relative to the COM1 base port (`0x3f8`).
pub const UART_BASE: u16 = 0x3f8;
pub const UART_LEN: u16 = 8;
/// Legacy COM1 interrupt line.
pub const UART_IRQ: u32 = 4;

const LSR_DATA_READY: u8 = 0x01;
const LSR_OVERRUN: u8 = 0x02;
const LSR_THRE: u8 = 0x20;
const LSR_TEMT: u8 = 0x40;
const IER_RX: u8 = 0x01;
const IER_THRE: u8 = 0x02;
const FCR_FIFO_ENABLE: u8 = 0x01;
const FCR_CLEAR_RX: u8 = 0x02;
const MCR_LOOPBACK: u8 = 0x10;

/// Bounded, thread-safe sink for bytes transmitted by the guest UART.
///
/// The host side `SerialOutput` is the observation surface for a native VM:
/// boot markers are matched against its snapshot, and MCP log tools read the
/// same buffer. Bytes past the configured cap are counted but not retained.
#[derive(Debug)]
pub struct SerialOutput {
    state: Mutex<SerialState>,
    changed: Condvar,
}

#[derive(Debug)]
struct SerialState {
    data: Vec<u8>,
    limit: usize,
    total_bytes: u64,
}

impl SerialOutput {
    pub fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(SerialState {
                data: Vec::with_capacity(limit.min(64 * 1024)),
                limit: limit.max(1),
                total_bytes: 0,
            }),
            changed: Condvar::new(),
        }
    }

    /// Append guest output and wake waiters. Empty slices are ignored.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.total_bytes = state.total_bytes.saturating_add(bytes.len() as u64);
        let room = state.limit.saturating_sub(state.data.len());
        if room > 0 {
            let take = room.min(bytes.len());
            state.data.extend_from_slice(&bytes[..take]);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Retained bytes as a lossy UTF-8 string (the kernel console is ASCII).
    pub fn snapshot(&self) -> String {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&state.data).into_owned()
    }

    /// Retained raw bytes.
    pub fn bytes(&self) -> Vec<u8> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data
            .clone()
    }

    /// Total bytes the guest transmitted, including bytes dropped by the cap.
    pub fn total_bytes(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_bytes
    }

    /// True when at least one byte was dropped after reaching the cap.
    pub fn truncated(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.total_bytes > state.data.len() as u64
    }

    /// Wait until `predicate` is true of the retained snapshot, or time out.
    pub fn wait_for(&self, timeout: Duration, predicate: impl Fn(&str) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if predicate(&String::from_utf8_lossy(&state.data)) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

/// Emulated National Semiconductor 16550-compatible UART (COM1).
///
/// The model is intentionally polled plus level-IRQ: transmitted bytes are
/// delivered synchronously, THRE is raised immediately, and interrupt state is
/// derived from IER/LSR/RX queue. It is sufficient for Linux `8250` and the
/// kernel serial console, and keeps the run loop free of asynchronous timers.
#[derive(Debug)]
pub struct Uart16550 {
    dll: u8,
    dlm: u8,
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    scratch: u8,
    thre_ip: bool,
    rx: VecDeque<u8>,
    irq_line: bool,
    pending_loopback: VecDeque<u8>,
}

impl Default for Uart16550 {
    fn default() -> Self {
        Self::new()
    }
}

impl Uart16550 {
    pub fn new() -> Self {
        Self {
            dll: 0,
            dlm: 0,
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            scratch: 0,
            thre_ip: false,
            rx: VecDeque::with_capacity(64),
            irq_line: false,
            pending_loopback: VecDeque::new(),
        }
    }

    /// Current state of the UART interrupt line (active high).
    pub fn irq_level(&self) -> bool {
        self.irq_line
    }

    /// Read one register. Reading RBR consumes a queued byte; reading IIR
    /// acknowledges a pending THRE interrupt exactly as a real 16550 does.
    pub fn read(&mut self, offset: u16) -> u8 {
        let dlab = self.lcr & 0x80 != 0;
        match offset {
            0 if dlab => self.dll,
            0 => {
                let value = self.rx.pop_front().unwrap_or(0);
                if self.rx.is_empty() {
                    self.flush_loopback_if_idle();
                }
                self.recompute_irq();
                value
            }
            1 if dlab => self.dlm,
            1 => self.ier,
            2 => {
                let (value, is_thre) = if self.ier & IER_RX != 0 && !self.rx.is_empty() {
                    (0x04, false)
                } else if self.ier & IER_THRE != 0 && self.thre_ip {
                    (0x02, true)
                } else if self.fcr & FCR_FIFO_ENABLE != 0 {
                    (0xc1, false)
                } else {
                    (0x01, false)
                };
                if is_thre {
                    // Reading IIR acknowledges the THRE interrupt. Writing the
                    // next byte to THR (or toggling IER bit 1) re-arms it.
                    self.thre_ip = false;
                }
                self.recompute_irq();
                value
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => self.line_status(),
            6 => self.modem_status(),
            7 => self.scratch,
            _ => 0,
        }
    }

    /// Write one register, forwarding non-loopback THR bytes to `tx`.
    pub fn write(&mut self, offset: u16, value: u8, tx: &mut dyn FnMut(u8)) {
        let dlab = self.lcr & 0x80 != 0;
        match offset {
            0 if dlab => self.dll = value,
            0 => {
                if self.mcr & MCR_LOOPBACK != 0 {
                    self.rx.push_back(value);
                } else {
                    tx(value);
                }
                self.thre_ip = self.ier & IER_THRE != 0;
                self.flush_loopback_if_idle();
                self.recompute_irq();
            }
            1 if dlab => self.dlm = value,
            1 => {
                self.ier = value & 0x0f;
                if self.ier & IER_THRE != 0 {
                    // Enabling the THRE interrupt while THR is empty raises it.
                    self.thre_ip = true;
                } else {
                    self.thre_ip = false;
                }
                self.recompute_irq();
            }
            2 => {
                self.fcr = value;
                if value & FCR_CLEAR_RX != 0 {
                    self.rx.clear();
                    self.pending_loopback.clear();
                }
                self.flush_loopback_if_idle();
                self.recompute_irq();
            }
            3 => self.lcr = value,
            4 => {
                let was_loopback = self.mcr & MCR_LOOPBACK != 0;
                self.mcr = value;
                if was_loopback && value & MCR_LOOPBACK == 0 {
                    self.rx.clear();
                    self.pending_loopback.clear();
                }
                self.recompute_irq();
            }
            7 => self.scratch = value,
            _ => {}
        }
    }

    /// Inject a byte as if it arrived on RX. Used by the host serial input
    /// bridge and by tests. Returns true when the queue accepted the byte.
    pub fn push_rx(&mut self, byte: u8) -> bool {
        if self.rx.len() >= 4096 {
            return false;
        }
        self.rx.push_back(byte);
        self.recompute_irq();
        true
    }

    /// Bytes received while MCR loopback mode is active, in arrival order.
    pub fn loopback_bytes(&self) -> Vec<u8> {
        self.pending_loopback.iter().copied().collect()
    }

    fn flush_loopback_if_idle(&mut self) {
        if self.mcr & MCR_LOOPBACK != 0 {
            self.pending_loopback.clear();
        }
    }

    fn line_status(&self) -> u8 {
        let mut value = LSR_THRE | LSR_TEMT;
        if !self.rx.is_empty() {
            value |= LSR_DATA_READY;
        }
        if self.rx.len() > 4096 {
            value |= LSR_OVERRUN;
        }
        value
    }

    fn modem_status(&self) -> u8 {
        if self.mcr & MCR_LOOPBACK != 0 {
            let mut value = 0u8;
            if self.mcr & 0x02 != 0 {
                value |= 0x20; // RTS -> CTS
            }
            if self.mcr & 0x01 != 0 {
                value |= 0x10; // DTR -> DSR
            }
            if self.mcr & 0x04 != 0 {
                value |= 0x40; // OUT1 -> RI
            }
            if self.mcr & 0x08 != 0 {
                value |= 0x80; // OUT2 -> DCD
            }
            value
        } else {
            0xb0 // DSR | CTS | DCD asserted by a connected host bridge
        }
    }

    fn recompute_irq(&mut self) {
        let rx_irq = self.ier & IER_RX != 0 && !self.rx.is_empty();
        let thre_irq = self.ier & IER_THRE != 0 && self.thre_ip;
        self.irq_line = rx_irq || thre_irq;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_state_is_tx_empty() {
        let mut uart = Uart16550::new();
        assert_eq!(uart.read(5) & (LSR_THRE | LSR_TEMT), LSR_THRE | LSR_TEMT);
        assert_eq!(uart.read(2), 0x01);
        assert!(!uart.irq_level());
    }

    #[test]
    fn transmitted_bytes_reach_sink_and_iir_acknowledges_thre() {
        let uart = Uart16550::new();
        let mut uart = uart;
        let mut bytes = Vec::new();
        uart.write(1, IER_THRE, &mut |b| bytes.push(b));
        assert!(uart.irq_level());
        assert_eq!(uart.read(2), 0x02);
        assert!(!uart.irq_level());
        uart.write(0, b'A', &mut |b| bytes.push(b));
        assert_eq!(bytes, b"A");
        assert!(uart.irq_level(), "THRE re-armed after THR write");
        assert_eq!(uart.read(2), 0x02);
    }

    #[test]
    fn fifo_flag_changes_no_interrupt_id() {
        let mut uart = Uart16550::new();
        uart.write(2, FCR_FIFO_ENABLE, &mut |_| {});
        assert_eq!(uart.read(2), 0xc1);
    }

    #[test]
    fn rx_byte_raises_data_interrupt_until_read() {
        let mut uart = Uart16550::new();
        uart.write(1, IER_RX, &mut |_| {});
        assert!(uart.push_rx(b'Z'));
        assert!(uart.irq_level());
        assert_eq!(uart.read(5) & LSR_DATA_READY, LSR_DATA_READY);
        assert_eq!(uart.read(0), b'Z');
        assert!(!uart.irq_level());
        assert_eq!(uart.read(0), 0);
    }

    #[test]
    fn dlab_switches_baud_latches() {
        let mut uart = Uart16550::new();
        uart.write(3, 0x80, &mut |_| {});
        uart.write(0, 0x0c, &mut |_| {});
        uart.write(1, 0x00, &mut |_| {});
        assert_eq!(uart.read(0), 0x0c);
        assert_eq!(uart.read(1), 0x00);
        uart.write(3, 0x03, &mut |_| {});
        assert_eq!(uart.read(3), 0x03);
    }

    #[test]
    fn loopback_does_not_emit_to_host() {
        let mut uart = Uart16550::new();
        let mut bytes = Vec::new();
        uart.write(4, MCR_LOOPBACK, &mut |b| bytes.push(b));
        uart.write(0, b'Q', &mut |b| bytes.push(b));
        assert!(bytes.is_empty());
        assert_eq!(uart.read(0), b'Q');
    }

    #[test]
    fn serial_output_is_bounded_and_counts_drops() {
        let sink = SerialOutput::new(4);
        sink.push(b"abcdef");
        assert_eq!(sink.snapshot(), "abcd");
        assert_eq!(sink.total_bytes(), 6);
        assert!(sink.truncated());
        assert!(sink.wait_for(Duration::from_millis(1), |s| s == "abcd"));
    }
}
