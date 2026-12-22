use serialport::{ SerialPort, FlowControl };
use std::io::Write;
use std::sync::Arc;
use std::time::{ Duration, Instant };
use tokio::sync::Mutex;

pub struct Printer {
    port: Box<dyn SerialPort>,
}

impl Printer {
    pub fn open(port_name: &str) -> Result<Self, serialport::Error> {
        let port = serialport
            ::new(port_name, 115_200)
            .timeout(Duration::from_millis(500))
            .flow_control(FlowControl::Hardware)
            .open()?;
        Ok(Self { port })
    }

    /// Проверка состояния принтера: 3 попытки DLE EOT 2.
    ///
    /// Каждая попытка:
    ///   1. Отправить [0x10, 0x04, 0x02] (DLE EOT 2 — статус офлайн).
    ///   2. Ждать ответа до 300 мс через bytes_to_read() + read()
    ///      (bytes_to_read — это ioctl(TIOCINQ), не блокируется).
    ///   3. Если ответ получен — расшифровать биты:
    ///        бит 2 (0x04) — крышка открыта
    ///        бит 5 (0x20) — нет бумаги
    ///        бит 6 (0x40) — ошибка
    ///      и вернуть Ok/Err.
    ///
    /// Если все 3 попытки не дали ответа — Err("printer: no response").
    pub fn probe(&mut self) -> Result<(), String> {
        const ATTEMPTS: u32 = 3;
        const RESPONSE_TIMEOUT: Duration = Duration::from_millis(300);

        for attempt in 1..=ATTEMPTS {
            // 1. Отправить DLE EOT 2
            if let Err(e) = self.port.write_all(&[0x10, 0x04, 0x02]) {
                return Err(format!("io: write DLE EOT failed: {e}"));
            }
            if let Err(e) = self.port.flush() {
                return Err(format!("io: flush DLE EOT failed: {e}"));
            }

            // 2. Ждать ответа через bytes_to_read + read
            let deadline = Instant::now() + RESPONSE_TIMEOUT;
            let mut response: Option<u8> = None;

            loop {
                match self.port.bytes_to_read() {
                    Ok(n) if n > 0 => {
                        let mut buf = [0u8; 1];
                        match self.port.read(&mut buf) {
                            Ok(1) => {
                                response = Some(buf[0]);
                                break;
                            }
                            Ok(_) => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                            Err(e) => {
                                return Err(format!("io: read DLE EOT failed: {e}"));
                            }
                        }
                    }
                    Ok(_) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        return Err(format!("io: bytes_to_read failed: {e}"));
                    }
                }
            }

            // 3. Если ответ получен — расшифровать и вернуть результат
            if let Some(status) = response {
                let cover_open = (status & 0x04) != 0;
                let paper_out = (status & 0x20) != 0;
                let error = (status & 0x40) != 0;

                tracing::debug!(
                    attempt,
                    status = %format!("0x{status:02X}"),
                    cover_open,
                    paper_out,
                    error,
                    "DLE EOT 2 response"
                );

                if cover_open {
                    return Err("printer: cover open".to_string());
                }
                if paper_out {
                    return Err("printer: paper out".to_string());
                }
                if error {
                    return Err("printer: error".to_string());
                }
                return Ok(());
            }

            // 4. Ответа нет — следующая попытка
            tracing::debug!(attempt, "no response to DLE EOT 2, retrying");
        }

        Err("printer: no response to DLE EOT 2 after 3 attempts".to_string())
    }

    /// Печать готового ESC/POS-буфера.
    pub fn print(&mut self, bytes: &[u8]) -> Result<(), std::io::Error> {
        self.port.write_all(&[0x1b, 0x40])?;
        self.port.flush()?;
        std::thread::sleep(Duration::from_millis(100));

        self.port.write_all(bytes)?;
        self.port.flush()?;
        std::thread::sleep(Duration::from_millis(100));

        self.port.flush()?;
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }
}

pub type SharedPrinter = Arc<Mutex<Printer>>;