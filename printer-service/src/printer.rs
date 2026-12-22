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
        // Отправляем DLE EOT 2
        self.port.write_all(&[0x10, 0x04, 0x02]).map_err(|e| format!("io: {e}"))?;
        self.port.flush().map_err(|e| format!("io: {e}"))?;

        // Ждём ответ с таймаутом через bytes_to_read
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        loop {
            match self.port.bytes_to_read() {
                Ok(n) if n > 0 => {
                    let mut buf = [0u8; 1];
                    match self.port.read(&mut buf) {
                        Ok(1) => {
                            let status = buf[0];
                            if (status & 0x04) != 0 {
                                return Err("printer: cover open".to_string());
                            }
                            return Ok(());
                        }
                        Ok(_) => {
                            continue;
                        }
                        Err(e) => {
                            return Err(format!("io: {e}"));
                        }
                    }
                }
                Ok(_) => {
                    if std::time::Instant::now() >= deadline {
                        return Err("printer: no response (timeout)".to_string());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(format!("io: {e}"));
                }
            }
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
