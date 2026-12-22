use serialport::{ SerialPort, FlowControl };
use std::io::{ Read, Write };
use std::sync::Arc;
use tokio::sync::Mutex;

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
        // Сначала проверяем через bytes_to_read
        self.port.bytes_to_read().map_err(|e| format!("io: {e}"))?;

        let mut buf = [0u8; 1];
        match self.port.read(&mut buf) {
            Ok(0) => {
                // read вернул 0 — подозрение на отключение USB, проверяем через ioctl
                // TIOCMGET: при нормальном соединении возвращает статус Modem,
                // при отключении возвращает -1, errno = ENODEV
                // В Rust serialport нет прямого TIOCMGET, нужен libc
                Err("io: device disconnected (read returned 0)".to_string())
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(()),
            Err(e) => Err(format!("io: {e}")),
        }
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
