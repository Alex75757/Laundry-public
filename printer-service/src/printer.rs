use serialport::{ SerialPort, FlowControl };
use std::io::{ Read, Write };
use std::sync::Arc;
use tokio::sync::Mutex;
use std::os::unix::io::AsRawFd;
pub struct Printer {
    port: Box<dyn SerialPort>,
}

impl Printer {
    /// (из отчёта принтера: RS232 115200bps, 8 bits, parity none, Hardware handshaking).
    pub fn open(port_name: &str) -> Result<Self, serialport::Error> {
        let port = serialport
            ::new(port_name, 115_200)
            .timeout(std::time::Duration::from_millis(500))
            .flow_control(FlowControl::Hardware)
            .open()?;
        Ok(Self { port })
    }

    pub fn probe(&mut self) -> Result<(), String> {
        let fd = self.port.as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLOUT,
            revents: 0,
        };
        let ret = unsafe { libc::poll(&mut pfd, 1, 0) }; // 非阻塞
        if ret > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            return Err("io: device disconnected (poll HUP/ERR)".to_string());
        }
        Ok(())
    }

    /// Печать готового ESC/POS-буфера.
    /// ESC @ (reset) → пауза → bytes → пауза → flush.
    /// bytes уже содержит текст, LF×3 и GS V A 0 (cut) — см. escpos.rs.
    pub fn print(&mut self, bytes: &[u8]) -> Result<(), std::io::Error> {
        // 1. ESC @ — инициализация (сброс настроек, очистка буфера)
        self.port.write_all(&[0x1b, 0x40])?;
        self.port.flush()?;
        std::thread::sleep(std::time::Duration::from_millis(100));

        // 2. Тело чека (текст + LF + cut)
        self.port.write_all(bytes)?;
        self.port.flush()?;
        std::thread::sleep(std::time::Duration::from_millis(100));

        // 3. Финальный flush; пауза, чтобы принтер закончил печать
        self.port.flush()?;
        std::thread::sleep(std::time::Duration::from_millis(500));
        Ok(())
    }
}

pub type SharedPrinter = Arc<Mutex<Printer>>;
