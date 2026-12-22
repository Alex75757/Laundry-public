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
        // 1. Отправить DLE EOT 2 (статус офлайн)
        let cmd = [0x10u8, 0x04, 0x02];
        self.port.write_all(&cmd).map_err(|e| format!("io: {e}"))?;
        self.port.flush().map_err(|e| format!("io: {e}"))?;

        // 2. Прочитать 1 байт ответа с таймаутом
        let mut buf = [0u8; 1];
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);

        loop {
            match self.port.read(&mut buf) {
                Ok(1) => {
                    break;
                } // получен 1 байт
                Ok(0) => {
                    return Err("io: device disconnected (EOF)".to_string());
                }
                Ok(_) => {
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    if std::time::Instant::now() >= deadline {
                        return Err("io: no response to DLE EOT (printer offline?)".to_string());
                    }
                }
                Err(e) => {
                    return Err(format!("io: {e}"));
                }
            }
        }

        // 3. Расшифровать статус
        let status = buf[0];
        let cover_open = (status & 0x04) != 0;
        let paper_out = (status & 0x20) != 0;

        if cover_open {
            return Err("printer: cover open".to_string());
        }
        if paper_out {
            return Err("printer: paper out".to_string());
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
